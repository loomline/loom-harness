use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, CompactionOutcome, CompactionTrigger,
    HookEvent, HookRegistry, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    RetryConfig, RetryMiddleware,
};

struct YieldPolls {
    remaining: usize,
}

impl Future for YieldPolls {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.remaining == 0 {
            Poll::Ready(())
        } else {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

struct AsyncYieldingCompactHook {
    completed_after: Arc<AtomicUsize>,
    failed_count: Arc<AtomicUsize>,
}

#[async_trait]
impl loom_core::Hook for AsyncYieldingCompactHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        match event {
            HookEvent::CompactAfter { .. } => {
                YieldPolls { remaining: 2 }.await;
                self.completed_after.fetch_add(1, Ordering::SeqCst);
            }
            HookEvent::CompactFailed { .. } => {
                self.failed_count.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn non_cancelled_async_compact_after_completes_before_reprojected_provider_call() {
    struct CompactOnceHandler {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl CompactionHandler for CompactOnceHandler {
        async fn compact(
            &self,
            _trigger: CompactionTrigger,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Some(vec![Message::user("compacted transcript")]))
            } else {
                Ok(None)
            }
        }
        async fn compact_with_cancel(
            &self,
            trigger: CompactionTrigger,
            _cancel: &CancellationToken,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            self.compact(trigger).await
        }
    }

    struct ReprojectionVerifyingProvider {
        calls: Arc<AtomicUsize>,
        overflow: bool,
        completed_after: Arc<AtomicUsize>,
    }
    impl ModelProvider for ReprojectionVerifyingProvider {
        fn name(&self) -> &str {
            "reprojection-verifying"
        }
        fn stream(&self, request: ModelRequest) -> loom_core::ModelStream {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.overflow && call == 0 {
                return Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                    LoomError::context_overflow("too long"),
                )]));
            }
            assert_eq!(
                self.completed_after.load(Ordering::SeqCst),
                1,
                "async CompactAfter hook must complete before re-projected provider call"
            );
            assert_eq!(
                request.messages,
                vec![Message::user("compacted transcript")]
            );
            Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                Message::assistant_text("reprojected ok"),
            )]))
        }
    }

    for with_retry in [false, true] {
        for overflow in [false, true] {
            let completed_after = Arc::new(AtomicUsize::new(0));
            let failed_count = Arc::new(AtomicUsize::new(0));
            let provider_calls = Arc::new(AtomicUsize::new(0));
            let mut hooks = HookRegistry::new();
            hooks.add(Arc::new(AsyncYieldingCompactHook {
                completed_after: completed_after.clone(),
                failed_count: failed_count.clone(),
            }));
            let compaction = Arc::new(
                CompactionMiddleware::new(Arc::new(CompactOnceHandler {
                    calls: AtomicUsize::new(0),
                }))
                .with_check_before_call(!overflow)
                .with_hooks(hooks.clone()),
            );
            let mut builder = Agent::builder(
                Arc::new(ReprojectionVerifyingProvider {
                    calls: provider_calls.clone(),
                    overflow,
                    completed_after: completed_after.clone(),
                }),
                "m",
            )
            .hooks(hooks);
            if with_retry {
                builder =
                    builder.middleware(Arc::new(RetryMiddleware::new(RetryConfig::default())));
            }
            let agent = builder.middleware(compaction).build();
            let (run, _steer) = agent
                .start(vec![], "hello", CancellationToken::new())
                .unwrap();
            let events: Vec<AgentEvent> = block_on(run.collect());

            assert_eq!(
                provider_calls.load(Ordering::SeqCst),
                if overflow { 2 } else { 1 }
            );
            assert_eq!(completed_after.load(Ordering::SeqCst), 1);
            assert_eq!(failed_count.load(Ordering::SeqCst), 0);
            assert!(events.iter().any(|e| matches!(
                e,
                AgentEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    error: None,
                    ..
                }
            )));
            assert_eq!(
                events.last(),
                Some(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Completed
                })
            );
        }
    }
}
