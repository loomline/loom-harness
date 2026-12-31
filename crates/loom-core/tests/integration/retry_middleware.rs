use loom_testing::ScriptedProvider;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, CompactionOutcome, CompactionTrigger,
    ErrorKind, ExecutionControl, ExecutionRef, LoomError, Message, Middleware, MiddlewareContext,
    MiddlewarePoint, ModelEvent, ModelRequest, ModelStream, Next, RetryConfig, RetryMiddleware,
    RetryOutcome, Role, StopReason, backoff_delay,
};

fn request() -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn make_next(
    responses: Vec<Vec<ModelEvent>>,
) -> (Next<ModelRequest, ModelStream>, Arc<AtomicUsize>) {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            let events = queue.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(async move { futures::stream::iter(events).boxed() })
        },
    );
    (next, calls)
}

fn fast_config(max_retries: u32) -> RetryConfig {
    RetryConfig::new(
        max_retries,
        Duration::from_millis(1),
        Duration::from_millis(10),
    )
    .with_jitter(false)
}

async fn call_mw(
    middleware: &RetryMiddleware,
    request: ModelRequest,
    next: Next<ModelRequest, ModelStream>,
) -> ModelStream {
    let attempt = request.attempt.clone();
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::new(attempt.cancel.clone());
    let ctx = MiddlewareContext::new(&exec, &ctrl, Some(&attempt), MiddlewarePoint::ModelCall, 16);
    middleware.model_call(&ctx, request, next).await
}

fn run_middleware(
    middleware: &RetryMiddleware,
    request: ModelRequest,
    next: Next<ModelRequest, ModelStream>,
) -> Vec<ModelEvent> {
    let attempt = request.attempt.clone();
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::new(attempt.cancel.clone());
    let ctx = MiddlewareContext::new(&exec, &ctrl, Some(&attempt), MiddlewarePoint::ModelCall, 16);
    block_on(async {
        let stream = middleware.model_call(&ctx, request, next).await;
        stream.collect().await
    })
}

#[test]
fn retry_config_defaults_and_getter() {
    let default = RetryConfig::default();
    assert_eq!(
        default,
        RetryConfig::new(3, Duration::from_millis(500), Duration::from_secs(30))
    );
    assert!(default.jitter);
    let middleware = RetryMiddleware::default();
    assert_eq!(middleware.config(), &RetryConfig::default());
}

#[test]
fn retryable_error_then_success_emits_retry_events() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let transient = LoomError::provider("transient");
    let (next, calls) = make_next(vec![
        vec![ModelEvent::Error(transient.clone())],
        vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "ok".into(),
            },
            ModelEvent::Message(Message::assistant_text("ok")),
        ],
    ]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[0],
        ModelEvent::RetryStart {
            attempt: 1,
            delay_ms: 1,
            reason: transient,
        }
    );
    assert_eq!(
        events[1],
        ModelEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Succeeded,
        }
    );
    assert_eq!(
        events[2],
        ModelEvent::TextDelta {
            index: 0,
            delta: "ok".into(),
        }
    );
    assert!(matches!(events[3], ModelEvent::Message(_)));
}

#[test]
fn agent_maps_retry_events_and_recovers() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::provider("transient"))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(RetryMiddleware::new(fast_config(2))))
        .build();
    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "hi", cancel).unwrap().0.collect());
    assert_eq!(provider.requests().len(), 2);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::RetryStart {
            attempt: 1,
            delay_ms: 1,
            reason,
        } if reason.kind == ErrorKind::Upstream
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Succeeded
        }
    )));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

#[test]
fn non_retryable_error_is_forwarded_without_events() {
    let middleware = RetryMiddleware::new(fast_config(3));
    let err = LoomError::new(ErrorKind::Auth, "bad key");
    let (next, calls) = make_next(vec![vec![ModelEvent::Error(err.clone())]]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(events, vec![ModelEvent::Error(err.with_attempts(1))]);
}

#[test]
fn no_retry_after_content_was_emitted() {
    let middleware = RetryMiddleware::new(fast_config(3));
    let (next, calls) = make_next(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "partial".into(),
        },
        ModelEvent::Error(LoomError::provider("boom")),
    ]]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(events.len(), 2);
    assert!(matches!(events[0], ModelEvent::TextDelta { .. }));
    assert!(matches!(events[1], ModelEvent::Error(_)));
}

#[test]
fn exhausted_retries_emit_retry_end_with_last_attempt() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let (next, calls) = make_next(vec![
        vec![ModelEvent::Error(LoomError::provider("e1"))],
        vec![ModelEvent::Error(LoomError::provider("e2"))],
        vec![ModelEvent::Error(LoomError::provider("e3"))],
    ]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        events,
        vec![
            ModelEvent::RetryStart {
                attempt: 1,
                delay_ms: 1,
                reason: LoomError::provider("e1"),
            },
            ModelEvent::RetryStart {
                attempt: 2,
                delay_ms: 2,
                reason: LoomError::provider("e2"),
            },
            ModelEvent::RetryEnd {
                attempt: 2,
                outcome: RetryOutcome::Exhausted,
            },
            ModelEvent::Error(LoomError::provider("e3").with_attempts(3)),
        ]
    );
}

#[test]
fn max_retries_zero_forwards_without_events() {
    let middleware = RetryMiddleware::new(fast_config(0));
    let (next, calls) = make_next(vec![vec![ModelEvent::Error(LoomError::provider("boom"))]]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        events,
        vec![ModelEvent::Error(
            LoomError::provider("boom").with_attempts(1)
        )]
    );
}

#[test]
fn retry_after_ms_overrides_backoff_and_is_clamped() {
    let middleware = RetryMiddleware::new(RetryConfig::new(
        1,
        Duration::from_secs(1),
        Duration::from_millis(100),
    ));
    let err = LoomError::provider("slow").with_retry_after_ms(5);
    let (next, _calls) = make_next(vec![
        vec![ModelEvent::Error(err.clone())],
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
    ]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(
        events[0],
        ModelEvent::RetryStart {
            attempt: 1,
            delay_ms: 5,
            reason: err,
        }
    );

    let middleware = RetryMiddleware::new(RetryConfig::new(
        1,
        Duration::from_secs(1),
        Duration::from_millis(100),
    ));
    let err = LoomError::provider("slow").with_retry_after_ms(5_000);
    let (next, _calls) = make_next(vec![
        vec![ModelEvent::Error(err.clone())],
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
    ]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(
        events[0],
        ModelEvent::RetryStart {
            attempt: 1,
            delay_ms: 100,
            reason: err,
        }
    );
}

#[test]
fn cancel_during_backoff_ends_with_cancelled() {
    let middleware = RetryMiddleware::new(
        RetryConfig::new(3, Duration::from_secs(5), Duration::from_secs(5)).with_jitter(false),
    );
    let (next, calls) = make_next(vec![vec![ModelEvent::Error(LoomError::provider("boom"))]]);
    let cancel = CancellationToken::new();
    let mut req = request();
    req.attempt.cancel = cancel.clone();
    let mut stream = block_on(call_mw(&middleware, req, next));
    let first = block_on(stream.next()).unwrap();
    assert!(matches!(
        first,
        ModelEvent::RetryStart {
            attempt: 1,
            delay_ms: 5000,
            ..
        }
    ));
    cancel.cancel();
    let rest: Vec<ModelEvent> = block_on(stream.collect());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(rest.len(), 2);
    assert_eq!(
        rest[0],
        ModelEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Cancelled,
        }
    );
    assert!(matches!(
        &rest[1],
        ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled
    ));
}

#[test]
fn cancel_during_retry_backoff_ends_agent_cancelled_without_error_event() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("transient"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(RetryMiddleware::new(
            RetryConfig::new(3, Duration::from_secs(5), Duration::from_secs(5)).with_jitter(false),
        )))
        .build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "hi", cancel.clone()).unwrap();
    loop {
        match block_on(run.next()) {
            Some(AgentEvent::RetryStart {
                attempt, delay_ms, ..
            }) => {
                assert_eq!(attempt, 1);
                assert_eq!(delay_ms, 5000);
                cancel.cancel();
                break;
            }
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before retry backoff"),
            Some(_) => {}
            None => panic!("run ended prematurely"),
        }
    }

    let rest: Vec<AgentEvent> = block_on(run.collect());
    assert!(
        !rest
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "cancellation during backoff must end cancelled without a terminal error"
    );
    assert_eq!(
        rest,
        vec![
            AgentEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Cancelled,
            },
            AgentEvent::MessageEnd {
                message: Message {
                    role: Role::Assistant,
                    content: vec![],
                    stop_reason: Some(StopReason::Cancelled),
                    usage: None,
                    provider: None,
                    model: None,
                    provenance: None,
                },
            },
            AgentEvent::TurnEnd { turn: 1 },
            AgentEvent::AgentEnd {
                reason: AgentEndReason::Cancelled
            },
        ]
    );
}

#[test]
fn zero_delay_retry_does_not_retry_after_cancel() {
    let middleware = RetryMiddleware::new(
        RetryConfig::new(3, Duration::ZERO, Duration::ZERO).with_jitter(false),
    );
    let (next, calls) = make_next(vec![
        vec![ModelEvent::Error(LoomError::provider("transient"))],
        vec![ModelEvent::Message(Message::assistant_text(
            "should not run",
        ))],
    ]);
    let cancel = CancellationToken::new();
    let mut req = request();
    req.attempt.cancel = cancel.clone();
    let mut stream = block_on(call_mw(&middleware, req, next));
    let first = block_on(stream.next()).unwrap();
    assert!(matches!(first, ModelEvent::RetryStart { attempt: 1, .. }));
    cancel.cancel();
    // Give the zero-length timer thread time to mark the delay ready so the
    // old left-biased select sees both futures ready.
    block_on(futures_timer::Delay::new(Duration::from_millis(25)));
    let rest: Vec<ModelEvent> = block_on(stream.collect());

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a cancelled retry must not start another attempt"
    );
    assert_eq!(
        rest[0],
        ModelEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Cancelled,
        }
    );
    assert!(matches!(
        &rest[1],
        ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled
    ));
}

#[test]
fn cancel_during_inflight_error_reports_cancelled() {
    let middleware = RetryMiddleware::new(fast_config(3));
    let cancel = CancellationToken::new();
    let cancel_for_stream = cancel.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            let cancel = cancel_for_stream.clone();
            Box::pin(async move {
                futures::stream::once(async move {
                    cancel.cancelled().await;
                    ModelEvent::Error(LoomError::provider("interrupted"))
                })
                .boxed()
            })
        },
    );
    let mut req = request();
    req.attempt.cancel = cancel.clone();
    let stream = block_on(call_mw(&middleware, req, next));
    let cancel_now = cancel.clone();
    let events = block_on(async {
        let collect = stream.collect::<Vec<_>>();
        let canceller = async move {
            futures_timer::Delay::new(Duration::from_millis(5)).await;
            cancel_now.cancel();
        };
        let (events, ()) = futures::future::join(collect, canceller).await;
        events
    });

    assert_eq!(
        events,
        vec![ModelEvent::Error(
            LoomError::cancel()
                .with_attempts(1)
                .with_details(serde_json::json!({
                    "interrupted_error": {
                        "kind": "upstream",
                        "message": "interrupted"
                    }
                }))
        )]
    );
}

#[test]
fn cancel_during_retry_attempt_error_emits_retry_end_cancelled() {
    let middleware = RetryMiddleware::new(fast_config(3));
    let cancel = CancellationToken::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_next = calls.clone();
    let cancel_for_stream = cancel.clone();
    let (started_tx, started_rx) = futures::channel::oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            let attempt = calls_for_next.fetch_add(1, Ordering::SeqCst);
            let cancel = cancel_for_stream.clone();
            let started_tx = started_tx.clone();
            Box::pin(async move {
                if attempt == 0 {
                    futures::stream::iter(vec![ModelEvent::Error(LoomError::provider("transient"))])
                        .boxed()
                } else {
                    let tx = started_tx.lock().unwrap().take();
                    futures::stream::once(async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        cancel.cancelled().await;
                        ModelEvent::Error(LoomError::provider("interrupted"))
                    })
                    .boxed()
                }
            })
        },
    );
    let mut req = request();
    req.attempt.cancel = cancel.clone();
    let mut stream = block_on(call_mw(&middleware, req, next));
    let first = block_on(stream.next()).unwrap();
    assert!(matches!(first, ModelEvent::RetryStart { attempt: 1, .. }));
    let cancel_after_started = async move {
        started_rx.await.unwrap();
        cancel.cancel();
    };
    let collect = stream.collect::<Vec<_>>();
    let (events, ()) =
        block_on(async { futures::future::join(collect, cancel_after_started).await });

    assert_eq!(
        events,
        vec![
            ModelEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Cancelled,
            },
            ModelEvent::Error(LoomError::cancel().with_attempts(2).with_details(
                serde_json::json!({
                    "interrupted_error": {
                        "kind": "upstream",
                        "message": "interrupted"
                    }
                })
            )),
        ]
    );
}

#[test]
fn cancel_during_pending_retry_attempt_emits_retry_end_cancelled() {
    let middleware = RetryMiddleware::new(fast_config(3));
    let cancel = CancellationToken::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_next = calls.clone();
    let (started_tx, started_rx) = futures::channel::oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            let attempt = calls_for_next.fetch_add(1, Ordering::SeqCst);
            let started_tx = started_tx.clone();
            Box::pin(async move {
                if attempt == 0 {
                    futures::stream::iter(vec![ModelEvent::Error(LoomError::provider("transient"))])
                        .boxed()
                } else {
                    let tx = started_tx.lock().unwrap().take();
                    futures::stream::once(async move {
                        if let Some(tx) = tx {
                            let _ = tx.send(());
                        }
                        futures::future::pending::<ModelEvent>().await
                    })
                    .boxed()
                }
            })
        },
    );
    let mut req = request();
    req.attempt.cancel = cancel.clone();
    let mut stream = block_on(call_mw(&middleware, req, next));
    let first = block_on(stream.next()).unwrap();
    assert!(matches!(first, ModelEvent::RetryStart { attempt: 1, .. }));

    let cancel_after_started = async move {
        started_rx.await.unwrap();
        cancel.cancel();
    };
    let join = futures::future::join(stream.collect::<Vec<_>>(), cancel_after_started);
    let timeout = futures_timer::Delay::new(Duration::from_secs(1));
    let events = match block_on(futures::future::select(Box::pin(join), Box::pin(timeout))) {
        futures::future::Either::Left(((events, ()), _)) => events,
        futures::future::Either::Right(_) => {
            panic!("retry middleware hung while an attempt stream was pending")
        }
    };

    assert_eq!(
        events,
        vec![
            ModelEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Cancelled,
            },
            ModelEvent::Error(LoomError::cancel()),
        ]
    );
}

#[test]
fn backoff_delay_exponential_clamping_and_retry_after() {
    let config =
        RetryConfig::new(3, Duration::from_millis(500), Duration::from_secs(30)).with_jitter(false);
    assert_eq!(backoff_delay(&config, 1, None), Duration::from_millis(500));
    assert_eq!(backoff_delay(&config, 2, None), Duration::from_secs(1));
    assert_eq!(backoff_delay(&config, 3, None), Duration::from_secs(2));
    assert_eq!(backoff_delay(&config, 4, None), Duration::from_secs(4));

    let clamped =
        RetryConfig::new(3, Duration::from_millis(500), Duration::from_secs(1)).with_jitter(false);
    assert_eq!(backoff_delay(&clamped, 5, None), Duration::from_secs(1));

    assert_eq!(
        backoff_delay(&config, 1, Some(Duration::from_secs(5))),
        Duration::from_secs(5)
    );
    assert_eq!(
        backoff_delay(&config, 1, Some(Duration::from_secs(60))),
        Duration::from_secs(30)
    );
}

#[test]
fn backoff_delay_jitter_range_and_retry_after_ignores_jitter() {
    let config = RetryConfig::new(3, Duration::from_secs(1), Duration::from_secs(30));
    assert!(config.jitter);
    for _ in 0..50 {
        let delay = backoff_delay(&config, 1, None);
        assert!(
            delay >= Duration::from_millis(750) && delay <= Duration::from_millis(1250),
            "jittered delay out of range: {delay:?}"
        );
    }
    // Server-provided retry_after is honored verbatim (still clamped to max).
    assert_eq!(
        backoff_delay(&config, 1, Some(Duration::from_millis(123))),
        Duration::from_millis(123)
    );
    // Final delay never exceeds max_backoff.
    let cap = RetryConfig::new(3, Duration::from_secs(2), Duration::from_secs(2));
    for _ in 0..50 {
        assert!(backoff_delay(&cap, 1, None) <= Duration::from_secs(2));
    }
}

#[test]
fn retry_skips_leading_compaction_metadata_before_retrying_error() {
    let trigger = CompactionTrigger::Manual;
    let metadata = |outcome: CompactionOutcome| {
        vec![
            ModelEvent::CompactionStart {
                trigger: trigger.clone(),
            },
            ModelEvent::CompactionEnd {
                trigger: trigger.clone(),
                outcome,
                error: None,
            },
        ]
    };

    let mut first_attempt = metadata(CompactionOutcome::Skipped);
    first_attempt.push(ModelEvent::Error(LoomError::new(
        ErrorKind::RateLimit,
        "slow down",
    )));
    let mut second_attempt = metadata(CompactionOutcome::Skipped);
    second_attempt.push(ModelEvent::TextDelta {
        index: 0,
        delta: "ok".into(),
    });

    let (next, calls) = make_next(vec![first_attempt, second_attempt]);
    let middleware = RetryMiddleware::new(fast_config(2));
    let events = run_middleware(&middleware, request(), next);

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::RetryStart { attempt: 1, .. })),
        "expected RetryStart, got {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            ModelEvent::RetryEnd {
                attempt: 1,
                outcome: RetryOutcome::Succeeded
            }
        )),
        "expected RetryEnd Succeeded, got {events:?}"
    );
    // Only the final attempt's compaction notices survive; the failed
    // attempt's metadata is discarded instead of being duplicated.
    let compaction_events = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                ModelEvent::CompactionStart { .. } | ModelEvent::CompactionEnd { .. }
            )
        })
        .count();
    assert_eq!(compaction_events, 2, "got {events:?}");
    assert!(events.iter().any(|event| matches!(
        event,
        ModelEvent::TextDelta { delta, .. } if delta == "ok"
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Error(_)))
    );
}

#[test]
fn retry_retains_context_replaced_for_next_attempt_and_emits_before_content() {
    let compacted = vec![Message::user("compacted-summary"), Message::user("latest")];
    let seen_requests = Arc::new(Mutex::new(Vec::<Vec<Message>>::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_clone = seen_requests.clone();
    let calls_clone = calls.clone();
    let compacted_for_attempt1 = compacted.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |req: ModelRequest| {
            seen_clone.lock().unwrap().push(req.messages.clone());
            let attempt = calls_clone.fetch_add(1, Ordering::SeqCst);
            let events = if attempt == 0 {
                vec![
                    ModelEvent::CompactionStart {
                        trigger: CompactionTrigger::Threshold {
                            estimated_tokens: 100,
                        },
                    },
                    ModelEvent::CompactionEnd {
                        trigger: CompactionTrigger::Threshold {
                            estimated_tokens: 100,
                        },
                        outcome: CompactionOutcome::Compacted,
                        error: None,
                    },
                    ModelEvent::ContextReplaced {
                        messages: compacted_for_attempt1.clone(),
                    },
                    ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429")),
                ]
            } else {
                vec![
                    ModelEvent::CompactionStart {
                        trigger: CompactionTrigger::Threshold {
                            estimated_tokens: 10,
                        },
                    },
                    ModelEvent::CompactionEnd {
                        trigger: CompactionTrigger::Threshold {
                            estimated_tokens: 10,
                        },
                        outcome: CompactionOutcome::Skipped,
                        error: None,
                    },
                    ModelEvent::Message(Message::assistant_text("ok")),
                ]
            };
            Box::pin(async move { futures::stream::iter(events).boxed() })
        },
    );

    let middleware = RetryMiddleware::new(fast_config(2));
    let events = run_middleware(&middleware, request(), next);

    let seen = seen_requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], vec![Message::user("hi")]);
    assert_eq!(seen[1], compacted);

    let replaced_pos = events
        .iter()
        .position(|event| matches!(event, ModelEvent::ContextReplaced { messages } if messages == &compacted))
        .expect("retained ContextReplaced must be emitted before content");
    let message_pos = events
        .iter()
        .position(|event| matches!(event, ModelEvent::Message(_)))
        .expect("assistant message");
    assert!(replaced_pos < message_pos, "got {events:?}");
    let replaced_count = events
        .iter()
        .filter(|event| matches!(event, ModelEvent::ContextReplaced { .. }))
        .count();
    assert_eq!(replaced_count, 1, "got {events:?}");
}

#[test]
fn retry_emits_retained_context_replaced_on_non_retryable_or_exhausted_error() {
    let compacted = vec![Message::user("compacted")];
    for terminal_err in [
        LoomError::new(ErrorKind::Auth, "fatal"),
        LoomError::new(ErrorKind::RateLimit, "still limited"),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let compacted_clone = compacted.clone();
        let next = Next::new(
            MiddlewarePoint::ModelCall,
            "retry",
            16,
            move |_req: ModelRequest| {
                let attempt = calls_clone.fetch_add(1, Ordering::SeqCst);
                let events = if attempt == 0 {
                    vec![
                        ModelEvent::ContextReplaced {
                            messages: compacted_clone.clone(),
                        },
                        ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429")),
                    ]
                } else {
                    vec![ModelEvent::Error(terminal_err.clone())]
                };
                Box::pin(async move { futures::stream::iter(events).boxed() })
            },
        );
        let middleware = RetryMiddleware::new(fast_config(1));
        let events = run_middleware(&middleware, request(), next);
        let replaced_pos = events
            .iter()
            .position(|event| matches!(event, ModelEvent::ContextReplaced { messages } if messages == &compacted))
            .expect("ContextReplaced must survive terminal error");
        let error_pos = events
            .iter()
            .position(|event| matches!(event, ModelEvent::Error(_)))
            .expect("terminal error");
        assert!(replaced_pos < error_pos, "got {events:?}");
    }
}

#[test]
fn retry_does_not_duplicate_context_replaced_when_later_attempt_replaces_again() {
    let first = vec![Message::user("compacted-1")];
    let second = vec![Message::user("compacted-2")];
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let first_clone = first.clone();
    let second_clone = second.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            let attempt = calls_clone.fetch_add(1, Ordering::SeqCst);
            let events = if attempt == 0 {
                vec![
                    ModelEvent::ContextReplaced {
                        messages: first_clone.clone(),
                    },
                    ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429")),
                ]
            } else {
                vec![
                    ModelEvent::ContextReplaced {
                        messages: second_clone.clone(),
                    },
                    ModelEvent::Message(Message::assistant_text("ok")),
                ]
            };
            Box::pin(async move { futures::stream::iter(events).boxed() })
        },
    );

    let middleware = RetryMiddleware::new(fast_config(2));
    let events = run_middleware(&middleware, request(), next);
    let replaced: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ContextReplaced { messages } => Some(messages.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(replaced, vec![second]);
}

#[test]
fn retry_emits_retained_context_replaced_when_retry_attempt_ends_empty() {
    let compacted = vec![Message::user("compacted")];
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let compacted_clone = compacted.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            let attempt = calls_clone.fetch_add(1, Ordering::SeqCst);
            let events = if attempt == 0 {
                vec![
                    ModelEvent::ContextReplaced {
                        messages: compacted_clone.clone(),
                    },
                    ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429")),
                ]
            } else {
                vec![]
            };
            Box::pin(async move { futures::stream::iter(events).boxed() })
        },
    );

    let middleware = RetryMiddleware::new(fast_config(1));
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::ContextReplaced { messages } => Some(messages.clone()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![compacted]
    );
}

#[test]
fn cancel_during_backoff_sleep_flushes_committed_compaction_and_context_replaced() {
    let compacted = vec![Message::user("compacted")];
    let compacted_clone = compacted.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            let compacted = compacted_clone.clone();
            Box::pin(async move {
                futures::stream::iter(vec![
                    ModelEvent::CompactionStart {
                        trigger: CompactionTrigger::Overflow { attempt: 1 },
                    },
                    ModelEvent::CompactionEnd {
                        trigger: CompactionTrigger::Overflow { attempt: 1 },
                        outcome: CompactionOutcome::Compacted,
                        error: None,
                    },
                    ModelEvent::ContextReplaced {
                        messages: compacted,
                    },
                    ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429")),
                ])
                .boxed()
            })
        },
    );

    let middleware = RetryMiddleware::new(
        RetryConfig::new(2, Duration::from_secs(30), Duration::from_secs(30)).with_jitter(false),
    );
    let cancel = CancellationToken::new();
    let mut req = request();
    req.attempt.cancel = cancel.clone();
    let mut stream = block_on(call_mw(&middleware, req, next));
    let first = block_on(stream.next()).unwrap();
    assert!(matches!(first, ModelEvent::RetryStart { attempt: 1, .. }));
    cancel.cancel();
    let rest: Vec<ModelEvent> = block_on(stream.collect());

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let compaction_pos = rest
        .iter()
        .position(|event| {
            matches!(
                event,
                ModelEvent::CompactionEnd {
                    outcome: CompactionOutcome::Compacted,
                    ..
                }
            )
        })
        .expect("committed CompactionEnd must flush before RetryEnd(Cancelled)");
    let replaced_pos = rest
        .iter()
        .position(|event| matches!(event, ModelEvent::ContextReplaced { messages } if messages == &compacted))
        .expect("ContextReplaced must flush before RetryEnd(Cancelled)");
    let retry_end_pos = rest
        .iter()
        .position(|event| {
            matches!(
                event,
                ModelEvent::RetryEnd {
                    attempt: 1,
                    outcome: RetryOutcome::Cancelled,
                }
            )
        })
        .expect("RetryEnd(Cancelled)");
    assert!(compaction_pos < retry_end_pos, "got {rest:?}");
    assert!(replaced_pos < retry_end_pos, "got {rest:?}");
    assert!(matches!(
        rest.last(),
        Some(ModelEvent::Error(err)) if err.kind == ErrorKind::Cancelled
    ));
}
