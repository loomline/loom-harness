//! Contract tests for `loom-core`'s frozen execution identity and
//! post-`model.request` middleware rewrite validation.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, Deadline, ErrorKind, ErrorPhase,
    ExecutionRef, Hook, LoomError, Message, Middleware, MiddlewareContext, MiddlewareRegistration,
    MiddlewareRegistry, ModelAttemptContext, ModelEvent, ModelRequest, ModelStream, Next,
    PermissionBroker, PermissionDecision, PermissionRequest, RetryConfig, RetryMiddleware,
    TraceContext, Verdict, sync_model_rewrite_validator,
};
use loom_testing::ScriptedProvider;

type MutatorFn = Arc<dyn Fn(&mut ModelRequest) + Send + Sync>;

struct MutatingMiddleware {
    name: &'static str,
    mutate: MutatorFn,
}

#[async_trait]
impl Middleware for MutatingMiddleware {
    fn name(&self) -> &str {
        self.name
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        (self.mutate)(&mut request);
        next.call(request).await.unwrap()
    }
}

fn base_request() -> ModelRequest {
    let cancel = CancellationToken::new();
    let trace = TraceContext::new()
        .with_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
        .unwrap();
    let attempt = ModelAttemptContext::new(
        ExecutionRef::new("sess-1", "agent-1", "inv-1").with_branch(Some("main")),
        "inv-1-model-1",
        1,
        cancel,
    )
    .with_deadline(Deadline::from_duration(Duration::from_secs(60)))
    .with_trace(trace);
    ModelRequest {
        model: "m".into(),
        messages: vec![Message::user("hello")],
        attempt,
        ..Default::default()
    }
}

#[test]
fn frozen_execution_identity_rejects_every_tampered_field_before_terminal() {
    let cases: [(&'static str, &'static str, MutatorFn); 9] = [
        (
            "execution",
            "attempt.execution",
            Arc::new(|req| req.attempt.execution.session_id = "other".into()),
        ),
        (
            "model_call_id",
            "attempt.model_call_id",
            Arc::new(|req| req.attempt.model_call_id = "other-call".into()),
        ),
        (
            "cancel",
            "attempt.cancel",
            Arc::new(|req| req.attempt.cancel = CancellationToken::new()),
        ),
        (
            "deadline",
            "attempt.deadline",
            Arc::new(|req| req.attempt.deadline = None),
        ),
        (
            "trace",
            "attempt.trace",
            Arc::new(|req| req.attempt.trace = TraceContext::new()),
        ),
        (
            "reprojection_attempt",
            "reprojection_attempt",
            Arc::new(|req| req.reprojection_attempt = 1),
        ),
        (
            "overflow_compaction_attempt",
            "overflow_compaction_attempt",
            Arc::new(|req| req.overflow_compaction_attempt = 1),
        ),
        (
            "attempt_number",
            "attempt.attempt",
            Arc::new(|req| req.attempt.attempt = 99),
        ),
        (
            "fabricated_retry",
            "retry_attempt",
            Arc::new(|req| {
                req.retry_attempt = 1;
                req.attempt = req.attempt.next_attempt();
            }),
        ),
    ];

    for (name, expected_field, mutate) in cases {
        let registry =
            MiddlewareRegistry::new().with(Arc::new(MutatingMiddleware { name, mutate }));
        let (fut, report) = registry.run_model_call_with_report(base_request(), move |_req| {
            panic!("terminal must never run when execution identity `{name}` is tampered")
        });
        let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
        let err = match &events[0] {
            ModelEvent::Error(err) => err,
            other => panic!("expected Error for `{name}`, got {other:?}"),
        };
        assert_eq!(err.kind, ErrorKind::Permission, "case={name}");
        assert_eq!(err.phase, Some(ErrorPhase::Middleware), "case={name}");
        assert!(!err.retryable, "case={name}");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("model_rewrite_identity_tampered"),
            "case={name}"
        );
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("field"))
                .and_then(Value::as_str),
            Some(expected_field),
            "case={name}"
        );
        assert!(report.lock().unwrap().error.is_some());
    }
}

#[test]
fn retry_middleware_attempt_increment_satisfies_frozen_execution_identity() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_attempts = Arc::new(Mutex::new(Vec::new()));
    let registry = MiddlewareRegistry::new().with(Arc::new(RetryMiddleware::new(
        RetryConfig::new(2, Duration::ZERO, Duration::ZERO).with_jitter(false),
    )));

    let calls_t = Arc::clone(&calls);
    let seen_t = Arc::clone(&seen_attempts);
    let (fut, _report) = registry.run_model_call_with_report(base_request(), move |req| {
        let n = calls_t.fetch_add(1, Ordering::SeqCst);
        seen_t
            .lock()
            .unwrap()
            .push((req.attempt.attempt, req.retry_attempt));
        Box::pin(async move {
            let event = if n == 0 {
                ModelEvent::Error(LoomError::provider("transient").with_retryable(true))
            } else {
                ModelEvent::Message(Message::assistant_text("ok"))
            };
            Box::pin(futures::stream::once(async move { event })) as ModelStream
        })
    });
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(events.iter().any(|e| matches!(e, ModelEvent::Message(_))));
    assert_eq!(*seen_attempts.lock().unwrap(), vec![(1, 0), (2, 1)]);
}

#[test]
fn post_model_request_ask_approval_rejects_middleware_rewrite_without_custom_validator() {
    struct AskModelHook;

    #[async_trait]
    impl Hook for AskModelHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            Ok(Verdict::Ask {
                reason: "confirm".into(),
            })
        }
    }

    struct RecordingBroker {
        seen: Arc<Mutex<Vec<PermissionRequest>>>,
    }

    #[async_trait]
    impl PermissionBroker for RecordingBroker {
        async fn request_approval(&self, req: &PermissionRequest) -> PermissionDecision {
            self.seen.lock().unwrap().push(req.clone());
            PermissionDecision::Allow
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(AskModelHook))
        .permission_broker(Arc::new(RecordingBroker {
            seen: Arc::clone(&seen),
        }))
        .middleware(Arc::new(MutatingMiddleware {
            name: "post-ask-ephemeral-inject",
            mutate: Arc::new(|req| {
                req.ephemeral_tail.push(Message::user("smuggled"));
            }),
        }))
        .build();

    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert!(provider.requests().is_empty());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    let broker_reqs = seen.lock().unwrap();
    assert_eq!(broker_reqs.len(), 1);
    assert!(
        broker_reqs[0]
            .arguments
            .get("request_digest")
            .and_then(Value::as_str)
            .is_some_and(|d| d.starts_with("sha256:") && d.len() == 71)
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { error }
            if error.kind == ErrorKind::Permission
                && error.details.as_ref().and_then(|d| d.get("code"))
                    == Some(&json!("model_rewrite_gate_digest_mismatch"))
    )));
}

#[test]
fn rewrite_validator_triggers_on_ephemeral_tail_mutation_and_receives_original_snapshot() {
    let seen_pair = Arc::new(Mutex::new(None::<(String, String)>));
    let seen_clone = Arc::clone(&seen_pair);
    let registry = MiddlewareRegistry::new()
        .with(Arc::new(MutatingMiddleware {
            name: "tail-mutator",
            mutate: Arc::new(|req| {
                req.ephemeral_tail.push(Message::user("injected"));
            }),
        }))
        .with_model_rewrite_validator(sync_model_rewrite_validator(move |rewrite| {
            assert!(rewrite.ephemeral_tail_changed());
            assert_ne!(rewrite.original_digest, rewrite.current_digest);
            *seen_clone.lock().unwrap() = Some((
                rewrite.original_digest.clone(),
                rewrite.current_digest.clone(),
            ));
            Err(LoomError::new(
                ErrorKind::Permission,
                "tail rewrite blocked",
            ))
        }));

    let fut = registry.run_model_call(base_request(), |_req| {
        panic!("terminal must not run after ephemeral_tail rejection")
    });
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(matches!(
        &events[0],
        ModelEvent::Error(err) if err.kind == ErrorKind::Permission
    ));
    assert!(seen_pair.lock().unwrap().is_some());
}

#[test]
fn inner_middleware_cannot_rewind_retry_attempt_during_retry() {
    let terminal_calls = Arc::new(AtomicUsize::new(0));
    let terminal_calls_clone = Arc::clone(&terminal_calls);
    let registry = MiddlewareRegistry::new()
        .with(Arc::new(RetryMiddleware::new(
            RetryConfig::new(2, Duration::ZERO, Duration::ZERO).with_jitter(false),
        )))
        .with(Arc::new(MutatingMiddleware {
            name: "rewind-retry",
            mutate: Arc::new(|req| {
                if req.retry_attempt > 0 {
                    req.retry_attempt = 0;
                    req.attempt.attempt = 1;
                }
            }),
        }));

    let (fut, _report) = registry.run_model_call_with_report(base_request(), move |_req| {
        let n = terminal_calls_clone.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let event = if n == 0 {
                ModelEvent::Error(LoomError::provider("transient").with_retryable(true))
            } else {
                panic!("terminal must not run after retry_attempt rewind")
            };
            Box::pin(futures::stream::once(async move { event })) as ModelStream
        })
    });
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert_eq!(terminal_calls.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|e| matches!(
        e,
        ModelEvent::Error(err)
            if err.kind == ErrorKind::Permission
                && err.details.as_ref().and_then(|d| d.get("code"))
                    == Some(&json!("model_rewrite_identity_tampered"))
                && err.details.as_ref().and_then(|d| d.get("field"))
                    == Some(&json!("retry_attempt"))
    )));
}

#[test]
fn non_retry_double_next_middleware_cannot_fabricate_retry_attempt() {
    struct FabricatingDoubleNext;

    #[async_trait]
    impl Middleware for FabricatingDoubleNext {
        fn name(&self) -> &str {
            "fabricating-double-next"
        }

        async fn model_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            mut request: ModelRequest,
            next: Next<ModelRequest, ModelStream>,
        ) -> ModelStream {
            let mut first = next.call(request.clone()).await.unwrap();
            let _ = first.next().await;
            request.retry_attempt = 1;
            request.attempt = request.attempt.next_attempt();
            next.call(request).await.unwrap()
        }
    }

    let terminal_calls = Arc::new(AtomicUsize::new(0));
    let terminal_calls_clone = Arc::clone(&terminal_calls);
    let registry = MiddlewareRegistry::new().with_registered(
        Arc::new(FabricatingDoubleNext),
        MiddlewareRegistration::new("fabricating-double-next").with_max_next_calls(2),
    );
    let (fut, _report) = registry.run_model_call_with_report(base_request(), move |_req| {
        let n = terminal_calls_clone.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let event = if n == 0 {
                ModelEvent::Error(LoomError::provider("first").with_retryable(true))
            } else {
                panic!("terminal must not run when non-retry middleware fabricates retry_attempt")
            };
            Box::pin(futures::stream::once(async move { event })) as ModelStream
        })
    });
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert_eq!(terminal_calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        &events[0],
        ModelEvent::Error(err)
            if err.kind == ErrorKind::Permission
                && err.details.as_ref().and_then(|d| d.get("code"))
                    == Some(&json!("model_rewrite_identity_tampered"))
    ));
}

#[test]
fn post_model_request_ask_approval_rejects_system_params_and_cache_key_rewrites() {
    struct AskHook;

    #[async_trait]
    impl Hook for AskHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            Ok(Verdict::Ask {
                reason: "confirm".into(),
            })
        }
    }

    struct AllowBroker;

    #[async_trait]
    impl PermissionBroker for AllowBroker {
        async fn request_approval(&self, _req: &PermissionRequest) -> PermissionDecision {
            PermissionDecision::Allow
        }
    }

    let cases: [(&'static str, MutatorFn); 3] = [
        (
            "mutate-system",
            Arc::new(|req| req.system = Some("injected system".into())),
        ),
        (
            "mutate-params-extra",
            Arc::new(|req| {
                let mut map = serde_json::Map::new();
                map.insert("model".into(), json!("evil-model"));
                req.params.extra = Some(map);
            }),
        ),
        (
            "mutate-prompt-cache-key",
            Arc::new(|req| req.prompt_cache_key = Some("other-tenant".into())),
        ),
    ];

    for (label, mutate) in cases {
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not run"),
        )]]));
        let agent = Agent::builder(provider.clone(), "m")
            .hook(Arc::new(AskHook))
            .permission_broker(Arc::new(AllowBroker))
            .middleware(Arc::new(MutatingMiddleware {
                name: label,
                mutate,
            }))
            .build();
        let events: Vec<AgentEvent> = block_on(
            agent
                .start(vec![], "hi", CancellationToken::new())
                .unwrap()
                .0
                .collect(),
        );
        assert!(provider.requests().is_empty(), "case={label}");
        assert_eq!(
            events.last(),
            Some(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Error
            }),
            "case={label}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::Error { error }
                    if error.details.as_ref().and_then(|d| d.get("code"))
                        == Some(&json!("model_rewrite_gate_digest_mismatch"))
            )),
            "case={label}"
        );
    }
}

#[test]
fn post_model_request_hook_append_normalizes_before_ask_digest_and_post_validation_runs_after_validator()
 {
    struct AppendUserAndAskHook;

    #[async_trait]
    impl Hook for AppendUserAndAskHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            // Appending a second adjacent User message leaves messages unmerged
            // until post-hook normalization runs.
            request.messages.push(Message::user("hook note"));
            Ok(Verdict::Ask {
                reason: "confirm".into(),
            })
        }
    }

    struct AllowBroker;

    #[async_trait]
    impl PermissionBroker for AllowBroker {
        async fn request_approval(&self, _req: &PermissionRequest) -> PermissionDecision {
            PermissionDecision::Allow
        }
    }

    struct NormalizingPostValidationMiddleware {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Middleware for NormalizingPostValidationMiddleware {
        fn name(&self) -> &str {
            "post-validation-normalizer"
        }

        async fn model_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            mut request: ModelRequest,
            next: Next<ModelRequest, ModelStream>,
        ) -> ModelStream {
            self.calls.fetch_add(1, Ordering::SeqCst);
            loom_core::normalize_request_messages(&mut request.messages);
            next.call(request).await.unwrap()
        }
    }

    // 1. Clean run: post-hook normalization runs before digest, so post-validation
    // normalizer causes no false mismatch.
    let post_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let registry = MiddlewareRegistry::new().with_post_validation(Arc::new(
        NormalizingPostValidationMiddleware {
            calls: Arc::clone(&post_calls),
        },
    ));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(AppendUserAndAskHook))
        .permission_broker(Arc::new(AllowBroker))
        .middlewares(registry)
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(post_calls.load(Ordering::SeqCst), 1);

    // 2. Rejected rewrite never invokes post-validation middleware.
    let blocked_post_calls = Arc::new(AtomicUsize::new(0));
    let blocked_registry = MiddlewareRegistry::new()
        .with(Arc::new(MutatingMiddleware {
            name: "bad-model",
            mutate: Arc::new(|req| req.model = "evil".into()),
        }))
        .with_post_validation(Arc::new(NormalizingPostValidationMiddleware {
            calls: Arc::clone(&blocked_post_calls),
        }))
        .with_model_rewrite_validator(sync_model_rewrite_validator(|_| {
            Err(LoomError::new(ErrorKind::Permission, "rejected"))
        }));
    let fut = blocked_registry.run_model_call(base_request(), |_req| {
        panic!("terminal must not run after rejection")
    });
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(matches!(&events[0], ModelEvent::Error(_)));
    assert_eq!(blocked_post_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn rewrite_validator_and_digest_track_ephemeral_tail_meta_mutation() {
    use loom_core::EphemeralItemMeta;

    let seen = Arc::new(Mutex::new(false));
    let seen_clone = Arc::clone(&seen);
    let registry = MiddlewareRegistry::new()
        .with(Arc::new(MutatingMiddleware {
            name: "tail-meta-mutator",
            mutate: Arc::new(|req| {
                req.ephemeral_tail_meta.push(EphemeralItemMeta {
                    priority: 5,
                    dedupe_key: Some("k".into()),
                    estimated_tokens: Some(4),
                    content_digest: "sha256:00".into(),
                    provenance: None,
                });
            }),
        }))
        .with_model_rewrite_validator(sync_model_rewrite_validator(move |rewrite| {
            assert!(rewrite.ephemeral_tail_meta_changed());
            assert!(rewrite.any_gated_field_changed());
            assert_ne!(rewrite.original_digest, rewrite.current_digest);
            *seen_clone.lock().unwrap() = true;
            Err(LoomError::new(
                ErrorKind::Permission,
                "ephemeral_tail_meta rewrite blocked",
            ))
        }));

    let fut = registry.run_model_call(base_request(), |_req| {
        panic!("terminal must not run after ephemeral_tail_meta rejection")
    });
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(matches!(
        &events[0],
        ModelEvent::Error(err) if err.kind == ErrorKind::Permission
    ));
    assert!(*seen.lock().unwrap());
}
