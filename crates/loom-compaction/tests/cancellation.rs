use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    CancellationToken, CompactionTrigger, ContentBlock, LoomError, Message, Middleware,
    ModelCallNext, ModelEvent, ModelRequest,
};

struct RecordingHandler {
    seen: Mutex<Option<CancellationToken>>,
}

#[async_trait]
impl CompactionHandler for RecordingHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        panic!("middleware must call the cancellation-aware method");
    }

    async fn compact_with_cancel(
        &self,
        _trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        *self.seen.lock().unwrap() = Some(cancel.clone());
        Ok(None)
    }
}

#[test]
fn middleware_forwards_request_cancel_token_to_handler() {
    let handler = Arc::new(RecordingHandler {
        seen: Mutex::new(None),
    });
    let middleware = CompactionMiddleware::new(handler.clone());
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        let events = vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("ok"),
        ]))];
        Box::pin(async move { futures::stream::iter(events).boxed() })
    });

    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_)))
    );
    let seen = handler
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("handler called");
    assert!(!seen.is_cancelled());
    cancel.cancel();
    assert!(
        seen.is_cancelled(),
        "handler must receive the request's cancellation token"
    );
}

struct CancellingHandler;

#[async_trait]
impl CompactionHandler for CancellingHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        Err(LoomError::cancel())
    }

    async fn compact_with_cancel(
        &self,
        _trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        cancel.cancel();
        Err(LoomError::cancel())
    }
}

#[test]
fn proactive_compaction_cancellation_stops_before_provider_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let middleware = CompactionMiddleware::new(Arc::new(CancellingHandler));
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_next = calls.clone();
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        calls_for_next.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            futures::stream::iter(vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("should not run"),
            ]))])
            .boxed()
        })
    });
    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "cancelled proactive compaction must not call the provider"
    );
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.kind == loom_core::ErrorKind::Cancelled),
        "expected cancellation error, got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_)))
    );
}

#[test]
fn overflow_compaction_cancellation_reports_cancelled_not_overflow() {
    use loom_core::ErrorKind;

    let middleware =
        CompactionMiddleware::new(Arc::new(CancellingHandler)).with_check_before_call(false);
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        Box::pin(async move {
            futures::stream::iter(vec![ModelEvent::Error(LoomError::context_overflow(
                "too long",
            ))])
            .boxed()
        })
    });
    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.kind == ErrorKind::Cancelled),
        "expected cancellation error, got {events:?}"
    );
}

struct PostCommitCancellingHandler;

#[async_trait]
impl CompactionHandler for PostCommitCancellingHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        Ok(Some(vec![Message::user("committed summary")]))
    }

    async fn compact_with_cancel(
        &self,
        _trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        cancel.cancel();
        Ok(Some(vec![Message::user("committed summary")]))
    }
}

struct RecordingCompactHook {
    events: Arc<Mutex<Vec<loom_core::HookEvent>>>,
}

#[async_trait]
impl loom_core::Hook for RecordingCompactHook {
    async fn on_event(&self, event: &loom_core::HookEvent) -> Result<(), LoomError> {
        if matches!(
            event,
            loom_core::HookEvent::CompactAfter { .. } | loom_core::HookEvent::CompactFailed { .. }
        ) {
            self.events.lock().unwrap().push(event.clone());
        }
        Ok(())
    }
}

#[test]
fn proactive_post_commit_cancel_emits_compact_after_end_and_context_replaced() {
    use loom_core::{CompactionOutcome, ErrorKind, HookEvent, HookRegistry};

    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingCompactHook {
        events: hook_events.clone(),
    }));
    let middleware =
        CompactionMiddleware::new(Arc::new(PostCommitCancellingHandler)).with_hooks(hooks);
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        panic!("provider must not be called after post-commit cancellation");
    });

    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });

    let end_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                ModelEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    error: None,
                    ..
                }
            )
        })
        .expect("CompactionEnd(Compacted) must be emitted");
    let replaced_pos = events
        .iter()
        .position(|e| matches!(e, ModelEvent::ContextReplaced { messages } if messages == &vec![Message::user("committed summary")]))
        .expect("ContextReplaced must be emitted before cancel error");
    let cancel_pos = events
        .iter()
        .position(|e| matches!(e, ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled))
        .expect("Error(Cancelled) must follow ContextReplaced");
    assert!(end_pos < replaced_pos && replaced_pos < cancel_pos);

    let recorded = hook_events.lock().unwrap().clone();
    assert_eq!(
        recorded
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { .. }))
            .count(),
        1
    );
    assert!(
        !recorded
            .iter()
            .any(|e| matches!(e, HookEvent::CompactFailed { .. }))
    );
}

#[test]
fn overflow_post_commit_cancel_emits_compact_after_end_and_context_replaced() {
    use loom_core::{CompactionOutcome, ErrorKind, HookEvent, HookRegistry};

    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingCompactHook {
        events: hook_events.clone(),
    }));
    let middleware = CompactionMiddleware::new(Arc::new(PostCommitCancellingHandler))
        .with_check_before_call(false)
        .with_hooks(hooks);
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        Box::pin(async move {
            futures::stream::iter(vec![ModelEvent::Error(LoomError::context_overflow(
                "too long",
            ))])
            .boxed()
        })
    });

    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });

    let end_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                ModelEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    error: None,
                    ..
                }
            )
        })
        .expect("CompactionEnd(Compacted) must be emitted");
    let replaced_pos = events
        .iter()
        .position(|e| matches!(e, ModelEvent::ContextReplaced { messages } if messages == &vec![Message::user("committed summary")]))
        .expect("ContextReplaced must be emitted before cancel error");
    let cancel_pos = events
        .iter()
        .position(|e| matches!(e, ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled))
        .expect("Error(Cancelled) must follow ContextReplaced");
    assert!(end_pos < replaced_pos && replaced_pos < cancel_pos);

    let recorded = hook_events.lock().unwrap().clone();
    assert_eq!(
        recorded
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { .. }))
            .count(),
        1
    );
    assert!(
        !recorded
            .iter()
            .any(|e| matches!(e, HookEvent::CompactFailed { .. }))
    );
}

#[test]
fn agent_with_retry_and_compaction_delivers_committed_events_on_post_commit_cancel() {
    use loom_core::{
        Agent, AgentEndReason, AgentEvent, CompactionOutcome, HookEvent, HookRegistry,
        ModelProvider, RetryConfig, RetryMiddleware,
    };

    struct NeverCalledProvider;
    impl ModelProvider for NeverCalledProvider {
        fn name(&self) -> &str {
            "never"
        }
        fn stream(&self, _request: ModelRequest) -> loom_core::ModelStream {
            panic!("provider must not be invoked after post-commit cancellation");
        }
    }

    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingCompactHook {
        events: hook_events.clone(),
    }));
    let compaction = Arc::new(
        CompactionMiddleware::new(Arc::new(PostCommitCancellingHandler)).with_hooks(hooks.clone()),
    );
    let retry = Arc::new(RetryMiddleware::new(RetryConfig::default()));

    let agent = Agent::builder(Arc::new(NeverCalledProvider), "m")
        .hooks(hooks)
        .middleware(retry)
        .middleware(compaction)
        .build();

    let (run, _steer) = agent
        .start(vec![], "hello", CancellationToken::new())
        .unwrap();
    let events: Vec<AgentEvent> = block_on(run.collect());

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::CompactionEnd {
                outcome: CompactionOutcome::Compacted,
                error: None,
                ..
            }
        )),
        "RetryMiddleware + Agent must deliver committed CompactionEnd(Compacted) on post-commit cancel: {events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    let recorded = hook_events.lock().unwrap().clone();
    assert_eq!(
        recorded
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { .. }))
            .count(),
        1
    );
    assert!(
        !recorded
            .iter()
            .any(|e| matches!(e, HookEvent::CompactFailed { .. }))
    );
}

#[test]
fn run_compact_summary_with_fallback_emits_compact_after_when_cancelled_post_summary() {
    use loom_core::{HookEvent, HookRegistry};

    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordingCompactHook {
        events: hook_events.clone(),
    }));
    let cancel = CancellationToken::new();
    let cancel_in_summarizer = cancel.clone();
    let summary = block_on(loom_compaction::run_compact_summary_with_fallback(
        &hooks,
        &[Message::user("hi")],
        &cancel,
        || async move {
            cancel_in_summarizer.cancel();
            Ok("final summary".to_string())
        },
    ))
    .unwrap();
    assert_eq!(summary, "final summary");
    assert_eq!(
        hook_events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { summary_len: 13 }))
            .count(),
        1
    );
}

struct YieldPolls {
    remaining: usize,
}

impl std::future::Future for YieldPolls {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.remaining == 0 {
            std::task::Poll::Ready(())
        } else {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }
}

struct AsyncYieldingCompactHook {
    completed_after: Arc<std::sync::atomic::AtomicUsize>,
    failed_count: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl loom_core::Hook for AsyncYieldingCompactHook {
    async fn on_event(&self, event: &loom_core::HookEvent) -> Result<(), LoomError> {
        match event {
            loom_core::HookEvent::CompactAfter { .. } => {
                // Force genuine multi-poll async suspension (like Lua/RPC or
                // tokio::task::yield_now) before recording completion.
                YieldPolls { remaining: 2 }.await;
                self.completed_after
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            loom_core::HookEvent::CompactFailed { .. } => {
                self.failed_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            _ => {}
        }
        Ok(())
    }
}

fn run_async_compact_after_case(with_retry: bool, overflow: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom_core::{
        Agent, AgentEndReason, AgentEvent, CompactionOutcome, HookRegistry, ModelProvider,
        RetryConfig, RetryMiddleware,
    };

    struct OverflowOnceProvider {
        calls: Arc<AtomicUsize>,
        overflow: bool,
    }
    impl ModelProvider for OverflowOnceProvider {
        fn name(&self) -> &str {
            "overflow-once"
        }
        fn stream(&self, _request: ModelRequest) -> loom_core::ModelStream {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.overflow && n == 0 {
                Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                    LoomError::context_overflow("too long"),
                )]))
            } else {
                panic!("provider must not be called after post-commit cancellation (call #{n})");
            }
        }
    }

    let completed_after = Arc::new(AtomicUsize::new(0));
    let failed_count = Arc::new(AtomicUsize::new(0));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(AsyncYieldingCompactHook {
        completed_after: completed_after.clone(),
        failed_count: failed_count.clone(),
    }));
    let compaction = Arc::new(
        CompactionMiddleware::new(Arc::new(PostCommitCancellingHandler))
            .with_check_before_call(!overflow)
            .with_hooks(hooks.clone()),
    );

    let mut builder = Agent::builder(
        Arc::new(OverflowOnceProvider {
            calls: provider_calls.clone(),
            overflow,
        }),
        "m",
    )
    .hooks(hooks);
    if with_retry {
        builder = builder.middleware(Arc::new(RetryMiddleware::new(RetryConfig::default())));
    }
    let agent = builder.middleware(compaction).build();

    let (run, _steer) = agent
        .start(vec![], "hello", CancellationToken::new())
        .unwrap();
    let events: Vec<AgentEvent> = block_on(run.collect());

    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        usize::from(overflow),
        "provider must not be re-invoked after post-commit cancellation"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::CompactionStart { .. }))
            .count(),
        1,
        "CompactionStart must be emitted once: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                AgentEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    error: None,
                    ..
                }
            ))
            .count(),
        1,
        "CompactionEnd(Compacted) must be delivered cleanly (with_retry={with_retry}, overflow={overflow}): {events:?}"
    );
    assert_eq!(
        completed_after.load(Ordering::SeqCst),
        1,
        "async CompactAfter hook must complete once after yielding (with_retry={with_retry}, overflow={overflow})"
    );
    assert_eq!(
        failed_count.load(Ordering::SeqCst),
        0,
        "CompactFailed must not fire after commit"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
}

#[test]
fn direct_agent_proactive_compaction_with_async_compact_after_survives_post_commit_cancel() {
    run_async_compact_after_case(false, false);
}

#[test]
fn direct_agent_overflow_compaction_with_async_compact_after_survives_post_commit_cancel() {
    run_async_compact_after_case(false, true);
}

#[test]
fn retry_and_compaction_proactive_with_async_compact_after_survives_post_commit_cancel() {
    run_async_compact_after_case(true, false);
}

#[test]
fn retry_and_compaction_overflow_with_async_compact_after_survives_post_commit_cancel() {
    run_async_compact_after_case(true, true);
}

#[test]
fn retry_wrapping_compaction_delivers_context_replaced_and_completes_async_compact_after() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom_core::{CompactionOutcome, ErrorKind, HookRegistry, RetryConfig, RetryMiddleware};

    for overflow in [false, true] {
        let completed_after = Arc::new(AtomicUsize::new(0));
        let failed_count = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookRegistry::new();
        hooks.add(Arc::new(AsyncYieldingCompactHook {
            completed_after: completed_after.clone(),
            failed_count: failed_count.clone(),
        }));
        let compaction = Arc::new(
            CompactionMiddleware::new(Arc::new(PostCommitCancellingHandler))
                .with_check_before_call(!overflow)
                .with_hooks(hooks),
        );
        let retry = RetryMiddleware::new(RetryConfig::default());
        let cancel = CancellationToken::new();
        let request = ModelRequest {
            model: "m".into(),
            system: None,
            messages: vec![Message::user("hi")],
            tools: vec![],
            params: Default::default(),
            attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
            ..Default::default()
        };
        let inner_next: ModelCallNext = Arc::new(move |_req: ModelRequest| {
            if overflow {
                Box::pin(async move {
                    futures::stream::iter(vec![ModelEvent::Error(LoomError::context_overflow(
                        "too long",
                    ))])
                    .boxed()
                })
            } else {
                panic!("provider must not be called in proactive mode");
            }
        });
        let compaction_clone = compaction.clone();
        let retry_next: ModelCallNext = Arc::new(move |req: ModelRequest| {
            let compaction = compaction_clone.clone();
            let inner_next = inner_next.clone();
            Box::pin(async move { compaction.model_call(req, inner_next).await })
        });

        let events = block_on(async {
            let stream = retry.model_call(request, retry_next).await;
            stream.collect::<Vec<_>>().await
        });

        let end_pos = events
            .iter()
            .position(|e| {
                matches!(
                    e,
                    ModelEvent::CompactionEnd {
                        outcome: CompactionOutcome::Compacted,
                        error: None,
                        ..
                    }
                )
            })
            .expect("RetryMiddleware must emit CompactionEnd(Compacted)");
        let replaced_pos = events
            .iter()
            .position(|e| matches!(e, ModelEvent::ContextReplaced { messages } if messages == &vec![Message::user("committed summary")]))
            .expect("RetryMiddleware must emit ContextReplaced");
        let cancel_pos = events
            .iter()
            .position(|e| matches!(e, ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled))
            .expect("RetryMiddleware must emit Error(Cancelled) after ContextReplaced");
        assert!(end_pos < replaced_pos && replaced_pos < cancel_pos);
        assert_eq!(completed_after.load(Ordering::SeqCst), 1);
        assert_eq!(failed_count.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn mid_compact_after_external_cancellation_completes_cleanly_with_and_without_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::channel::oneshot;
    use loom_core::{
        Agent, AgentEndReason, AgentEvent, CompactionOutcome, ErrorKind, HookRegistry,
        ModelProvider, RetryConfig, RetryMiddleware,
    };

    struct SucceedingHandler;
    #[async_trait]
    impl CompactionHandler for SucceedingHandler {
        async fn compact(
            &self,
            _trigger: CompactionTrigger,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            Ok(Some(vec![Message::user("committed summary")]))
        }
        async fn compact_with_cancel(
            &self,
            _trigger: CompactionTrigger,
            _cancel: &CancellationToken,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            Ok(Some(vec![Message::user("committed summary")]))
        }
    }

    struct BarrierCompactAfterHook {
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<Option<oneshot::Receiver<()>>>,
        completed_after: Arc<AtomicUsize>,
        failed_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl loom_core::Hook for BarrierCompactAfterHook {
        async fn on_event(&self, event: &loom_core::HookEvent) -> Result<(), LoomError> {
            match event {
                loom_core::HookEvent::CompactAfter { .. } => {
                    let entered = self.entered.lock().unwrap().take();
                    if let Some(tx) = entered {
                        let _ = tx.send(());
                    }
                    let release = self.release.lock().unwrap().take();
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                    self.completed_after.fetch_add(1, Ordering::SeqCst);
                }
                loom_core::HookEvent::CompactFailed { .. } => {
                    self.failed_count.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            Ok(())
        }
    }

    struct OverflowOnceProvider {
        calls: Arc<AtomicUsize>,
        overflow: bool,
    }
    impl ModelProvider for OverflowOnceProvider {
        fn name(&self) -> &str {
            "overflow-once"
        }
        fn stream(&self, _request: ModelRequest) -> loom_core::ModelStream {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.overflow && n == 0 {
                Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                    LoomError::context_overflow("too long"),
                )]))
            } else {
                panic!("provider must not be called after mid-CompactAfter cancellation");
            }
        }
    }

    // 1. Agent + optional RetryMiddleware (proactive & overflow).
    for with_retry in [false, true] {
        for overflow in [false, true] {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            let completed_after = Arc::new(AtomicUsize::new(0));
            let failed_count = Arc::new(AtomicUsize::new(0));
            let provider_calls = Arc::new(AtomicUsize::new(0));

            let mut hooks = HookRegistry::new();
            hooks.add(Arc::new(BarrierCompactAfterHook {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(Some(release_rx)),
                completed_after: completed_after.clone(),
                failed_count: failed_count.clone(),
            }));
            let compaction = Arc::new(
                CompactionMiddleware::new(Arc::new(SucceedingHandler))
                    .with_check_before_call(!overflow)
                    .with_hooks(hooks.clone()),
            );
            let mut builder = Agent::builder(
                Arc::new(OverflowOnceProvider {
                    calls: provider_calls.clone(),
                    overflow,
                }),
                "m",
            )
            .hooks(hooks);
            if with_retry {
                builder =
                    builder.middleware(Arc::new(RetryMiddleware::new(RetryConfig::default())));
            }
            let agent = builder.middleware(compaction).build();
            let cancel = CancellationToken::new();
            let cancel_for_task = cancel.clone();
            let (run, _steer) = agent.start(vec![], "hello", cancel).unwrap();

            let events: Vec<AgentEvent> = block_on(async {
                let collect = run.collect::<Vec<_>>();
                let canceller = async move {
                    entered_rx.await.expect("CompactAfter entered");
                    cancel_for_task.cancel();
                    YieldPolls { remaining: 2 }.await;
                    let _ = release_tx.send(());
                };
                let (events, ()) = futures::future::join(collect, canceller).await;
                events
            });

            assert_eq!(provider_calls.load(Ordering::SeqCst), usize::from(overflow));
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(
                        e,
                        AgentEvent::CompactionEnd {
                            outcome: CompactionOutcome::Compacted,
                            error: None,
                            ..
                        }
                    ))
                    .count(),
                1,
                "CompactionEnd(Compacted) missing (with_retry={with_retry}, overflow={overflow}): {events:?}"
            );
            assert_eq!(completed_after.load(Ordering::SeqCst), 1);
            assert_eq!(failed_count.load(Ordering::SeqCst), 0);
            assert_eq!(
                events.last(),
                Some(&AgentEvent::AgentEnd {
                    reason: AgentEndReason::Cancelled
                })
            );
        }
    }

    // 2. Direct RetryMiddleware wrapping CompactionMiddleware to assert
    // ContextReplaced order on mid-CompactAfter external cancellation.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let completed_after = Arc::new(AtomicUsize::new(0));
    let failed_count = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(BarrierCompactAfterHook {
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
        completed_after: completed_after.clone(),
        failed_count: failed_count.clone(),
    }));
    let compaction =
        Arc::new(CompactionMiddleware::new(Arc::new(SucceedingHandler)).with_hooks(hooks));
    let retry = RetryMiddleware::new(RetryConfig::default());
    let cancel = CancellationToken::new();
    let cancel_for_task = cancel.clone();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel),
        ..Default::default()
    };
    let inner_next: ModelCallNext =
        Arc::new(|_req: ModelRequest| panic!("provider must not be called"));
    let compaction_clone = compaction.clone();
    let retry_next: ModelCallNext = Arc::new(move |req: ModelRequest| {
        let compaction = compaction_clone.clone();
        let inner_next = inner_next.clone();
        Box::pin(async move { compaction.model_call(req, inner_next).await })
    });
    let events = block_on(async {
        let stream = retry.model_call(request, retry_next).await;
        let collect = stream.collect::<Vec<_>>();
        let canceller = async move {
            entered_rx.await.expect("CompactAfter entered");
            cancel_for_task.cancel();
            YieldPolls { remaining: 2 }.await;
            let _ = release_tx.send(());
        };
        let (events, ()) = futures::future::join(collect, canceller).await;
        events
    });
    let end_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                ModelEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    error: None,
                    ..
                }
            )
        })
        .expect("CompactionEnd(Compacted)");
    let replaced_pos = events
        .iter()
        .position(|e| {
            matches!(e, ModelEvent::ContextReplaced { messages } if messages == &vec![Message::user("committed summary")])
        })
        .expect("ContextReplaced");
    let cancel_pos = events
        .iter()
        .position(|e| matches!(e, ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled))
        .expect("Error(Cancelled)");
    assert!(end_pos < replaced_pos && replaced_pos < cancel_pos);
    assert_eq!(completed_after.load(Ordering::SeqCst), 1);
    assert_eq!(failed_count.load(Ordering::SeqCst), 0);
}

#[test]
fn non_cancelled_async_compact_after_completes_before_reprojected_provider_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use loom_core::{
        Agent, AgentEndReason, AgentEvent, CompactionOutcome, HookRegistry, ModelProvider,
        RetryConfig, RetryMiddleware,
    };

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
