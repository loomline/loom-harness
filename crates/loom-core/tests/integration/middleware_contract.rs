//! Contract tests for unified `MiddlewareContext`/`Next`, per-point ordering,
//! `revoke_scope`, `NextBudget`, `MiddlewareReport`, buffered stream mode, and
//! host-evaluated `HookMatcher`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_core::{
    CancellationToken, DEFAULT_COMPACTION_MAX_NEXT_CALLS, ErrorKind, Hook, HookEvent, HookMatcher,
    HookPoint, HookRegistration, HookRegistry, LoomError, Message, Middleware, MiddlewareContext,
    MiddlewarePoint, MiddlewareRegistration, MiddlewareRegistry, ModelAttemptContext, ModelEvent,
    ModelRequest, ModelStream, Next, StreamMode, SystemPrompt, ToolAnnotations, ToolCallContext,
    ToolCallPayload, ToolExposure, ToolGate, ToolResult, ToolResultAction, ToolSpec,
};
use serde_json::json;

struct OrderedLayer {
    label: &'static str,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Middleware for OrderedLayer {
    fn name(&self) -> &str {
        self.label
    }

    async fn tool_call(
        &self,
        ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        assert_eq!(ctx.point, MiddlewarePoint::ToolCall);
        self.log.lock().unwrap().push(self.label);
        next.call(call).await.unwrap()
    }
}

#[test]
fn middleware_registry_orders_by_slot_stage_seq_and_revokes_scope() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut registry = MiddlewareRegistry::new();
    registry.add_registered(
        Arc::new(OrderedLayer {
            label: "ext-late",
            log: log.clone(),
        }),
        MiddlewareRegistration::new("ext-late")
            .with_point(MiddlewarePoint::ToolCall)
            .with_slot_order(2)
            .with_stage(10)
            .with_scope("gen-1"),
    );
    registry.add_registered(
        Arc::new(OrderedLayer {
            label: "ext-default-1",
            log: log.clone(),
        }),
        MiddlewareRegistration::new("ext-default-1")
            .with_point(MiddlewarePoint::ToolCall)
            .with_slot_order(2)
            .with_stage(0)
            .with_scope("gen-1"),
    );
    registry.add_registered(
        Arc::new(OrderedLayer {
            label: "host-first",
            log: log.clone(),
        }),
        MiddlewareRegistration::new("host-first")
            .with_point(MiddlewarePoint::ToolCall)
            .with_slot_order(0),
    );
    registry.add_registered(
        Arc::new(OrderedLayer {
            label: "ext-default-2",
            log: log.clone(),
        }),
        MiddlewareRegistration::new("ext-default-2")
            .with_point(MiddlewarePoint::ToolCall)
            .with_slot_order(2)
            .with_stage(0),
    );
    // ModelCall-only layer must not run during tool_call dispatch.
    registry.add_registered(
        Arc::new(OrderedLayer {
            label: "model-only",
            log: log.clone(),
        }),
        MiddlewareRegistration::new("model-only")
            .with_point(MiddlewarePoint::ModelCall)
            .with_slot_order(0),
    );

    let call = ToolCallContext::new("c1", "read", json!({}), CancellationToken::new());
    let _ = block_on(registry.run_tool_call(call, |_| Box::pin(async { ToolResult::text("ok") })));
    assert_eq!(
        *log.lock().unwrap(),
        vec!["host-first", "ext-default-1", "ext-default-2", "ext-late"]
    );
    let report = registry
        .last_report_for(MiddlewarePoint::ToolCall)
        .expect("tool_call report recorded");
    assert_eq!(report.point, MiddlewarePoint::ToolCall);
    assert_eq!(report.next_calls, 1);
    assert_eq!(report.adopted_attempt, Some(1));
    assert!(report.short_circuited_by.is_none());

    assert_eq!(registry.revoke_scope("gen-1"), 2);
    log.lock().unwrap().clear();
    let call = ToolCallContext::new("c2", "read", json!({}), CancellationToken::new());
    let _ = block_on(registry.run_tool_call(call, |_| Box::pin(async { ToolResult::text("ok") })));
    assert_eq!(*log.lock().unwrap(), vec!["host-first", "ext-default-2"]);
}

#[test]
fn compaction_next_budget_allows_default_retries_and_rejects_excess() {
    struct RetryCompactOnce;

    #[async_trait]
    impl Middleware for RetryCompactOnce {
        fn name(&self) -> &str {
            "retry-compact-once"
        }

        async fn compaction(
            &self,
            ctx: &MiddlewareContext<'_>,
            messages: Vec<Message>,
            next: Next<Vec<Message>, Result<String, LoomError>>,
        ) -> Result<String, LoomError> {
            assert_eq!(ctx.point, MiddlewarePoint::Compaction);
            assert_eq!(ctx.next_budget, DEFAULT_COMPACTION_MAX_NEXT_CALLS);
            let first = next.call(messages.clone()).await?;
            if first.is_ok() {
                return first;
            }
            next.call(messages).await?
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let registry = MiddlewareRegistry::new().with(Arc::new(RetryCompactOnce));
    let summary = block_on(
        registry.run_compaction(vec![Message::user("hi")], move |_| {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    Err(LoomError::provider("transient"))
                } else {
                    Ok("recovered-summary".to_string())
                }
            })
        }),
    )
    .expect("compaction retry within budget should succeed");
    assert_eq!(summary, "recovered-summary");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let report = registry
        .last_report_for(MiddlewarePoint::Compaction)
        .expect("compaction report");
    assert_eq!(report.next_calls, 2);
    assert_eq!(report.adopted_attempt, Some(2));

    struct TripleCompact;

    #[async_trait]
    impl Middleware for TripleCompact {
        fn name(&self) -> &str {
            "triple-compact"
        }

        async fn compaction(
            &self,
            _ctx: &MiddlewareContext<'_>,
            messages: Vec<Message>,
            next: Next<Vec<Message>, Result<String, LoomError>>,
        ) -> Result<String, LoomError> {
            let _ = next.call(messages.clone()).await?;
            let _ = next.call(messages.clone()).await?;
            next.call(messages).await?
        }
    }

    let excess = MiddlewareRegistry::new().with(Arc::new(TripleCompact));
    let err = block_on(excess.run_compaction(vec![], |_| Box::pin(async { Ok("ok".into()) })))
        .expect_err("3rd compaction next call must exceed DEFAULT_COMPACTION_MAX_NEXT_CALLS");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    let report = excess
        .last_report_for(MiddlewarePoint::Compaction)
        .expect("excess report");
    assert_eq!(report.next_calls, 2);
    assert!(report.error.is_some());
}

#[test]
fn system_prompt_middleware_records_report_and_short_circuit() {
    struct ShortPrompt;

    #[async_trait]
    impl Middleware for ShortPrompt {
        fn name(&self) -> &str {
            "short-prompt"
        }

        async fn system_prompt(
            &self,
            ctx: &MiddlewareContext<'_>,
            prompt: SystemPrompt,
            _next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
        ) -> Result<SystemPrompt, LoomError> {
            assert_eq!(ctx.point, MiddlewarePoint::SystemPrompt);
            Ok(prompt)
        }
    }

    let registry = MiddlewareRegistry::new().with(Arc::new(ShortPrompt));
    let _ = block_on(
        registry.run_system_prompt(SystemPrompt::new(), |_| panic!("terminal must not run")),
    )
    .unwrap();
    let report = registry
        .last_report_for(MiddlewarePoint::SystemPrompt)
        .expect("system_prompt report");
    assert_eq!(report.next_calls, 0);
    assert_eq!(report.short_circuited_by.as_deref(), Some("short-prompt"));
}

#[test]
fn requires_complete_response_buffers_stream_and_reports_ttft_cost() {
    struct BufferingLayer;

    #[async_trait]
    impl Middleware for BufferingLayer {
        fn name(&self) -> &str {
            "buffer-all"
        }

        fn stream_mode(&self) -> StreamMode {
            StreamMode::RequiresCompleteResponse
        }

        async fn model_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            request: ModelRequest,
            next: Next<ModelRequest, ModelStream>,
        ) -> ModelStream {
            next.call(request).await.unwrap()
        }
    }

    let registry = MiddlewareRegistry::new().with(Arc::new(BufferingLayer));
    let second_released = Arc::new(AtomicUsize::new(0));
    let second_flag = Arc::clone(&second_released);
    let req = ModelRequest {
        model: "m".into(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let (fut, report) = registry.run_model_call_with_report(req, move |_| {
        let second_flag = Arc::clone(&second_flag);
        Box::pin(async move {
            Box::pin(async_stream::stream! {
                yield ModelEvent::TextDelta { index: 0, delta: "a".into() };
                futures_timer::Delay::new(Duration::from_millis(25)).await;
                second_flag.store(1, Ordering::SeqCst);
                yield ModelEvent::Message(Message::assistant_text("ab"));
            }) as ModelStream
        })
    });
    block_on(async {
        let mut stream = fut.await;
        let first = stream.next().await.expect("first buffered event");
        assert!(matches!(first, ModelEvent::TextDelta { .. }));
        assert_eq!(
            second_released.load(Ordering::SeqCst),
            1,
            "RequiresCompleteResponse must buffer until stream completion before yielding first event"
        );
        let second = stream.next().await.expect("second buffered event");
        assert!(matches!(second, ModelEvent::Message(_)));
        assert!(stream.next().await.is_none());
    });
    let snap = report.lock().unwrap().clone();
    assert!(snap.buffered);
    assert!(
        snap.ttft_cost_ms.unwrap_or(0) >= 20,
        "expected ttft_cost_ms to reflect buffering delay, got {:?}",
        snap.ttft_cost_ms
    );
}

#[test]
fn hook_matcher_skips_unmatched_tool_hooks_without_consuming_once() {
    struct CountingHook {
        before: AtomicUsize,
        after: AtomicUsize,
        events: AtomicUsize,
    }

    #[async_trait]
    impl Hook for CountingHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            self.before.fetch_add(1, Ordering::SeqCst);
            Ok(ToolGate::Allow)
        }

        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            self.after.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResultAction::Continue)
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _event: &HookEvent,
        ) -> Result<(), LoomError> {
            self.events.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn payload(name: &str, namespace: Option<&str>, read_only: bool) -> ToolCallPayload {
        let annotations = ToolAnnotations {
            read_only_hint: read_only,
            ..Default::default()
        };
        let spec = ToolSpec {
            name: name.to_string(),
            description: String::new(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: loom_core::ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: namespace.map(str::to_string),
            default_active: true,
            annotations: annotations.clone(),
            result_compactability: Default::default(),
        };
        let call = ToolCallContext::new("c1", name, json!({}), CancellationToken::new());
        ToolCallPayload::from_context(&call, spec, None, read_only)
    }

    let hook = Arc::new(CountingHook {
        before: AtomicUsize::new(0),
        after: AtomicUsize::new(0),
        events: AtomicUsize::new(0),
    });
    let registry = HookRegistry::new();
    let matcher = HookMatcher::new()
        .with_tool_name("fs_*")
        .with_namespace("fs")
        .with_read_only(true);
    let _ = registry.register(
        hook.clone(),
        HookRegistration::new("fs-ro-once")
            .with_point(HookPoint::ToolBefore)
            .with_once(true)
            .with_matcher(matcher.clone()),
    );
    let _ = registry.register(
        hook.clone(),
        HookRegistration::new("fs-ro-after")
            .with_point(HookPoint::ToolAfter)
            .with_matcher(matcher),
    );
    let _ = registry.register(
        hook.clone(),
        HookRegistration::new("fs-start")
            .with_notify_point(HookPoint::ToolStart)
            .with_matcher(HookMatcher::new().with_tool_name("fs_*")),
    );

    block_on(async {
        let ctx = loom_core::ReadonlyContext::default();
        // Non-matching tool name, namespace, and read_only must all be skipped.
        let mut net = payload("net_fetch", Some("net"), true);
        let _ = registry.before_tool_call(&ctx, &mut net).await.unwrap();
        let mut res = ToolResult::text("ok");
        registry
            .after_tool_call(&ctx, &net, &mut res)
            .await
            .unwrap();
        registry
            .emit(
                &ctx,
                &HookEvent::ToolCallStart {
                    tool_call_id: "c1".into(),
                    tool_name: "net_fetch".into(),
                    arguments: json!({}),
                },
            )
            .await
            .unwrap();
        assert_eq!(hook.before.load(Ordering::SeqCst), 0);
        assert_eq!(hook.after.load(Ordering::SeqCst), 0);
        assert_eq!(hook.events.load(Ordering::SeqCst), 0);

        // Matching tool triggers `before` (consuming `once`), `after`, and `start`.
        let mut fs_ro = payload("fs_read", Some("fs"), true);
        let _ = registry.before_tool_call(&ctx, &mut fs_ro).await.unwrap();
        registry
            .after_tool_call(&ctx, &fs_ro, &mut res)
            .await
            .unwrap();
        registry
            .emit(
                &ctx,
                &HookEvent::ToolCallStart {
                    tool_call_id: "c2".into(),
                    tool_name: "fs_read".into(),
                    arguments: json!({}),
                },
            )
            .await
            .unwrap();
        assert_eq!(hook.before.load(Ordering::SeqCst), 1);
        assert_eq!(hook.after.load(Ordering::SeqCst), 1);
        assert_eq!(hook.events.load(Ordering::SeqCst), 1);

        // Second matching call does NOT re-run the `once` before hook.
        let _ = registry.before_tool_call(&ctx, &mut fs_ro).await.unwrap();
        assert_eq!(hook.before.load(Ordering::SeqCst), 1);
    });
}
