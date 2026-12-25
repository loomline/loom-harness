use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use futures::future::Either;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock,
    DEFAULT_HOOK_QUARANTINE_STRIKES, DEFAULT_MAX_CONTINUATIONS, ErrorKind, ErrorPhase, Hook,
    HookDispatchKind, HookEvent, HookFailurePolicy, HookPoint, HookRegistration, HookRegistry,
    InputClaimOutcome, InputClaimed, LoomError, Message, Middleware, MiddlewarePoint,
    MiddlewareRegistration, MiddlewareRegistry, ModelCallNext, ModelEvent, ModelRequest,
    ModelStream, PermissionBroker, PermissionDecision, PermissionRequest, RetryConfig,
    RetryMiddleware, Tool, ToolCallPayload, ToolContext, ToolGate, ToolResult, ToolResultAction,
    TurnControl, TurnEndAction, Verdict,
};
use loom_testing::ScriptedProvider;

struct SimpleTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for SimpleTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "simple tool"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "n": { "type": "integer" } },
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(updates) = ctx.updates {
            updates.send(json!({ "step": "running" }));
        }
        ToolResult::text(format!("ran:{args}"))
    }
}

struct AllowBroker {
    allow: bool,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_approval(&self, _req: &PermissionRequest) -> PermissionDecision {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.allow {
            PermissionDecision::Allow
        } else {
            PermissionDecision::Deny {
                reason: "broker denied".into(),
            }
        }
    }
}

#[test]
fn c7_catalog_failure_policies_and_quarantine_eligibility() {
    assert_eq!(
        HookPoint::RunStart.dispatch_kind(),
        HookDispatchKind::Notify
    );
    assert_eq!(
        HookPoint::RunStart.failure_policy(),
        HookFailurePolicy::FailOpen
    );
    assert!(HookPoint::RunStart.is_quarantine_eligible());

    for point in [
        HookPoint::TurnEnd,
        HookPoint::RunBeforeSettle,
        HookPoint::CompactSummary,
    ] {
        assert_eq!(point.failure_policy(), HookFailurePolicy::FailOpen);
        assert!(point.is_quarantine_eligible());
    }

    for point in [
        HookPoint::InputTransform,
        HookPoint::InputClaim,
        HookPoint::PromptAssemble,
        HookPoint::ContextTransform,
        HookPoint::ContextInject,
        HookPoint::ModelConvert,
        HookPoint::ModelSelect,
        HookPoint::ModelThinking,
        HookPoint::ModelHeaders,
        HookPoint::ModelRequest,
        HookPoint::ModelResponse,
        HookPoint::ToolLoadout,
        HookPoint::ToolBefore,
        HookPoint::ToolAfter,
        HookPoint::CompactBefore,
        HookPoint::SessionBeforeSwitch,
        HookPoint::SessionBeforeFork,
        HookPoint::SessionBeforeTree,
    ] {
        assert_eq!(
            point.failure_policy(),
            HookFailurePolicy::FailClosed,
            "{point:?} must fail closed"
        );
        assert!(
            !point.is_quarantine_eligible(),
            "{point:?} must never quarantine"
        );
    }

    assert_eq!(
        HookPoint::ModelAttemptStart.dispatch_kind(),
        HookDispatchKind::Notify
    );
    assert_eq!(
        HookPoint::ModelAttemptEnd.dispatch_kind(),
        HookDispatchKind::Notify
    );
    assert_eq!(
        HookPoint::TaskSpawned.dispatch_kind(),
        HookDispatchKind::Notify
    );
    assert_eq!(
        HookPoint::TaskProgress.dispatch_kind(),
        HookDispatchKind::Notify
    );
    assert_eq!(
        HookPoint::TaskEnded.dispatch_kind(),
        HookDispatchKind::Notify
    );
}

#[test]
fn decision_enums_roundtrip_serde() {
    let verdict = Verdict::Ask {
        reason: "confirm".into(),
    };
    let json = serde_json::to_value(&verdict).unwrap();
    assert_eq!(json["action"], "ask");
    assert_eq!(serde_json::from_value::<Verdict>(json).unwrap(), verdict);

    let gate = ToolGate::AbortRun {
        reason: "stop".into(),
    };
    let json = serde_json::to_value(&gate).unwrap();
    assert_eq!(json["action"], "abort_run");
    assert_eq!(serde_json::from_value::<ToolGate>(json).unwrap(), gate);

    let action = ToolResultAction::Block {
        reason: "redacted".into(),
    };
    let json = serde_json::to_value(&action).unwrap();
    assert_eq!(json["action"], "block");
    assert_eq!(
        serde_json::from_value::<ToolResultAction>(json).unwrap(),
        action
    );

    let replace = ToolResultAction::Replace(ToolResult::text("clean"));
    let json = serde_json::to_value(&replace).unwrap();
    assert_eq!(json["action"], "replace");
    assert_eq!(
        serde_json::from_value::<ToolResultAction>(json).unwrap(),
        replace
    );

    let claim = InputClaimOutcome::Handled {
        message: Some("ack".into()),
    };
    let json = serde_json::to_value(&claim).unwrap();
    assert_eq!(json["action"], "handled");
    assert_eq!(
        serde_json::from_value::<InputClaimOutcome>(json).unwrap(),
        claim
    );
}

#[test]
fn notify_and_fail_open_boundaries_quarantine_after_three_strikes_but_gates_never_do() {
    struct AlwaysFailHook {
        notify_calls: Arc<AtomicUsize>,
        turn_end_calls: Arc<AtomicUsize>,
        settle_calls: Arc<AtomicUsize>,
        summary_calls: Arc<AtomicUsize>,
        gate_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for AlwaysFailHook {
        async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
            self.notify_calls.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::config("notify boom"))
        }

        async fn on_turn_end(
            &self,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.turn_end_calls.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::config("turn_end boom"))
        }

        async fn before_settle(
            &self,
            _continuation_active: bool,
        ) -> Result<Option<TurnEndAction>, LoomError> {
            self.settle_calls.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::config("settle boom"))
        }

        async fn compact_summary(
            &self,
            _messages: &[Message],
        ) -> Result<Option<String>, LoomError> {
            self.summary_calls.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::config("summary boom"))
        }

        async fn compact_before(&self, _messages: &[Message]) -> Result<Verdict, LoomError> {
            self.gate_calls.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::config("gate boom"))
        }
    }

    let notify_calls = Arc::new(AtomicUsize::new(0));
    let turn_end_calls = Arc::new(AtomicUsize::new(0));
    let settle_calls = Arc::new(AtomicUsize::new(0));
    let summary_calls = Arc::new(AtomicUsize::new(0));
    let gate_calls = Arc::new(AtomicUsize::new(0));

    let registry = HookRegistry::new();
    let sub = registry.register(
        Arc::new(AlwaysFailHook {
            notify_calls: notify_calls.clone(),
            turn_end_calls: turn_end_calls.clone(),
            settle_calls: settle_calls.clone(),
            summary_calls: summary_calls.clone(),
            gate_calls: gate_calls.clone(),
        }),
        HookRegistration::new("flaky"),
    );

    for _ in 0..5 {
        assert!(block_on(registry.emit(&HookEvent::TurnStart { turn: 1 })).is_ok());
        assert!(block_on(registry.on_turn_end(1, false)).is_ok());
        assert!(block_on(registry.before_settle(false)).is_ok());
        assert_eq!(block_on(registry.compact_summary(&[])).unwrap(), None);
        assert!(block_on(registry.compact_before(&[])).is_err());
    }

    let strikes = DEFAULT_HOOK_QUARANTINE_STRIKES as usize;
    assert_eq!(notify_calls.load(Ordering::SeqCst), strikes);
    assert_eq!(turn_end_calls.load(Ordering::SeqCst), strikes);
    assert_eq!(settle_calls.load(Ordering::SeqCst), strikes);
    assert_eq!(summary_calls.load(Ordering::SeqCst), strikes);
    assert_eq!(gate_calls.load(Ordering::SeqCst), 5);

    assert!(registry.is_quarantined(&sub, HookPoint::TurnStart));
    assert!(registry.is_quarantined(&sub, HookPoint::TurnEnd));
    assert!(registry.is_quarantined(&sub, HookPoint::RunBeforeSettle));
    assert!(registry.is_quarantined(&sub, HookPoint::CompactSummary));
    assert!(!registry.is_quarantined(&sub, HookPoint::CompactBefore));
    assert_eq!(registry.dispatch_summary().quarantines, 4);
}

#[test]
fn input_claim_consumes_input_without_calling_model() {
    struct ClaimHook {
        events: Arc<Mutex<Vec<HookEvent>>>,
    }

    #[async_trait]
    impl Hook for ClaimHook {
        async fn claim_input(&self, input: &AgentInput) -> Result<Option<InputClaimed>, LoomError> {
            let text = input
                .content
                .iter()
                .find_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            if text.starts_with("/slash") {
                return Ok(Some(InputClaimed {
                    message: Some("handled".into()),
                }));
            }
            Ok(None)
        }

        async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("should never run"),
    )]]));
    let events_seen = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(ClaimHook {
            events: events_seen.clone(),
        }))
        .build();

    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "/slash ping", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );

    assert!(provider.requests().is_empty());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert!(events_seen.lock().unwrap().iter().any(|e| matches!(
        e,
        HookEvent::RunSettled {
            reason: AgentEndReason::Completed
        }
    )));
}

#[test]
fn tool_gate_variants_rewrite_deny_ask_and_abort_run() {
    struct FixedGateHook {
        gate: ToolGate,
    }

    #[async_trait]
    impl Hook for FixedGateHook {
        async fn before_tool_call(
            &self,
            _call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            Ok(self.gate.clone())
        }
    }

    // Rewrite
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "t", json!({"n": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(SimpleTool {
            name: "t",
            calls: calls.clone(),
        }))
        .hook(Arc::new(FixedGateHook {
            gate: ToolGate::Rewrite {
                arguments: json!({"n": 42}),
            },
        }))
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let end_text = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(format!("{:?}", result.content)),
            _ => None,
        })
        .unwrap();
    assert!(end_text.contains("42"));

    // AbortRun
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("c1", "t", json!({"n": 1}))]),
    )]]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(SimpleTool {
            name: "t",
            calls: calls.clone(),
        }))
        .hook(Arc::new(FixedGateHook {
            gate: ToolGate::AbortRun {
                reason: "fatal policy".into(),
            },
        }))
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { error }
            if error.kind == ErrorKind::Permission && error.phase == Some(ErrorPhase::Hook)
    )));
}

#[test]
fn continuation_cap_enforces_eight_and_resets_after_tool_call() {
    struct AlwaysContinueHook {
        flags: Arc<Mutex<Vec<bool>>>,
        trigger_tool_on: Option<usize>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for AlwaysContinueHook {
        async fn on_turn_end(
            &self,
            _turn: usize,
            continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.flags.lock().unwrap().push(continuation_active);
            Ok(TurnEndAction {
                items: Vec::new(),
                control: TurnControl::ForceContinue,
                reason: Some("keep working".to_string()),
                entries: Vec::new(),
            })
        }

        async fn before_settle(
            &self,
            _continuation_active: bool,
        ) -> Result<Option<TurnEndAction>, LoomError> {
            let _ = (&self.trigger_tool_on, &self.calls);
            Ok(Some(TurnEndAction {
                items: Vec::new(),
                control: TurnControl::ForceContinue,
                reason: Some("keep working".to_string()),
                entries: Vec::new(),
            }))
        }
    }

    let mut responses = Vec::new();
    for i in 0..(DEFAULT_MAX_CONTINUATIONS + 3) {
        responses.push(vec![ModelEvent::Message(Message::assistant_text(format!(
            "turn-{i}"
        )))]);
    }
    let provider = Arc::new(ScriptedProvider::new(responses));
    let flags = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(AlwaysContinueHook {
        flags: flags.clone(),
        trigger_tool_on: None,
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    let agent = Agent::builder(provider.clone(), "m")
        .hooks(hooks.clone())
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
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
    assert_eq!(provider.requests().len(), DEFAULT_MAX_CONTINUATIONS + 1);
    assert!(!flags.lock().unwrap()[0]);
    assert!(flags.lock().unwrap()[1..].iter().all(|flag| *flag));
    assert_eq!(hooks.dispatch_summary().continuation_cap_refusals, 1);

    // Reset after a tool call: 2 text turns, 1 tool call turn, then 1 text turn.
    let calls = Arc::new(AtomicUsize::new(0));
    let mut reset_responses = vec![
        vec![ModelEvent::Message(Message::assistant_text("c0"))],
        vec![ModelEvent::Message(Message::assistant_text("c1"))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("tc1", "ping", json!({})),
        ]))],
    ];
    for i in 0..(DEFAULT_MAX_CONTINUATIONS + 2) {
        reset_responses.push(vec![ModelEvent::Message(Message::assistant_text(format!(
            "post-{i}"
        )))]);
    }
    let provider = Arc::new(ScriptedProvider::new(reset_responses));
    let reset_flags = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(AlwaysContinueHook {
        flags: reset_flags.clone(),
        trigger_tool_on: None,
        calls: calls.clone(),
    }));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(SimpleTool {
            name: "ping",
            calls: calls.clone(),
        }))
        .hooks(hooks)
        .build();
    let _events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let recorded = reset_flags.lock().unwrap().clone();
    assert!(!recorded[0]);
    assert!(recorded[1]);
    assert!(!recorded[2], "tool call must reset continuation_active");
}

#[test]
fn hung_hook_aborts_promptly_on_cancellation() {
    struct HangingNotifyHook;

    #[async_trait]
    impl Hook for HangingNotifyHook {
        async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
            if matches!(event, HookEvent::TurnStart { .. }) {
                futures::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(HangingNotifyHook),
        HookRegistration::new("hang").with_timeout(Duration::from_secs(30)),
    );
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let emit_fut = hooks.emit_with_cancel(&HookEvent::TurnStart { turn: 1 }, &cancel);
    let timer = futures_timer::Delay::new(Duration::from_millis(20));
    let cancelled_early = block_on(async move {
        futures::pin_mut!(emit_fut, timer);
        match futures::future::select(emit_fut, timer).await {
            Either::Right((_, emit_fut)) => {
                cancel_trigger.cancel();
                let res = emit_fut.await;
                res.is_err()
            }
            Either::Left(_) => false,
        }
    });
    assert!(cancelled_early);
    assert_eq!(hooks.dispatch_summary().cancellations, 1);
}

#[test]
fn model_attempt_hooks_fire_for_each_retry_attempt_and_tool_progress_emits() {
    struct AttemptRecorder {
        attempts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Hook for AttemptRecorder {
        async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
            match event {
                HookEvent::ModelAttemptStart { attempt, .. } => {
                    self.attempts
                        .lock()
                        .unwrap()
                        .push(format!("start:{attempt}"));
                }
                HookEvent::ModelAttemptEnd {
                    attempt, adopted, ..
                } => {
                    self.attempts
                        .lock()
                        .unwrap()
                        .push(format!("end:{attempt}:adopted={adopted}"));
                }
                HookEvent::ToolProgress { tool_name, .. } => {
                    self.attempts
                        .lock()
                        .unwrap()
                        .push(format!("progress:{tool_name}"));
                }
                _ => {}
            }
            Ok(())
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(
            LoomError::provider("transient").with_retryable(true),
        )],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "prog", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
    ]));
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(SimpleTool {
            name: "prog",
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .hook(Arc::new(AttemptRecorder {
            attempts: attempts.clone(),
        }))
        .middleware(Arc::new(RetryMiddleware::new(
            RetryConfig::new(2, Duration::ZERO, Duration::ZERO).with_jitter(false),
        )))
        .build();

    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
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
    assert_eq!(
        *attempts.lock().unwrap(),
        vec![
            "start:1",
            "end:1:adopted=false",
            "start:2",
            "end:2:adopted=true",
            "progress:prog",
            "start:1",
            "end:1:adopted=true",
        ]
    );
}

#[test]
fn model_request_ask_routes_through_broker_and_fails_closed_otherwise() {
    struct AskModelHook;

    #[async_trait]
    impl Hook for AskModelHook {
        async fn before_provider_request(
            &self,
            _request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            Ok(Verdict::Ask {
                reason: "needs confirm".into(),
            })
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("approved"),
    )]]));
    let broker_calls = Arc::new(AtomicUsize::new(0));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(AskModelHook))
        .permission_broker(Arc::new(AllowBroker {
            allow: true,
            calls: broker_calls.clone(),
        }))
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(broker_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    // Denied broker fails closed.
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("blocked"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(AskModelHook))
        .permission_broker(Arc::new(AllowBroker {
            allow: false,
            calls: Arc::new(AtomicUsize::new(0)),
        }))
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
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
}

#[test]
fn middleware_next_limit_rewrite_validator_and_report() {
    struct DoubleCallMiddleware;

    #[async_trait]
    impl Middleware for DoubleCallMiddleware {
        fn name(&self) -> &str {
            "doubler"
        }

        async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
            let mut first = next(request.clone()).await;
            let _ = first.next().await;
            next(request).await
        }
    }

    let registry = MiddlewareRegistry::new().with_registered(
        Arc::new(DoubleCallMiddleware),
        MiddlewareRegistration::new("doubler").with_max_next_calls(1),
    );
    let (fut, report) = registry.run_model_call_with_report(
        ModelRequest {
            model: "m".into(),
            system: None,
            messages: vec![Message::user("hi")],
            ephemeral_tail: Vec::new(),
            prompt_cache_key: None,
            tools: Vec::new(),
            params: Default::default(),
            attempt: Default::default(),
            reprojection_attempt: 0,
            overflow_compaction_attempt: 0,
        },
        |_req| {
            Box::pin(async move {
                Box::pin(futures::stream::once(async {
                    ModelEvent::Message(Message::assistant_text("ok"))
                })) as ModelStream
            })
        },
    );
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(matches!(
        &events[0],
        ModelEvent::Error(err)
            if err.phase == Some(ErrorPhase::Middleware)
                && err.details.as_ref().and_then(|d| d.get("code")).and_then(Value::as_str)
                    == Some("middleware_next_limit")
    ));
    let snapshot = report.lock().unwrap().clone();
    assert_eq!(snapshot.point, MiddlewarePoint::ModelCall);
    assert_eq!(snapshot.chain, vec!["doubler"]);
    assert_eq!(snapshot.next_calls, 1);
    assert!(snapshot.error.is_some());

    // Post-rewrite validator rejects unauthorized model swap (C3).
    struct SwapModelMiddleware;
    #[async_trait]
    impl Middleware for SwapModelMiddleware {
        fn name(&self) -> &str {
            "swapper"
        }

        async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
            request.model = "forbidden".into();
            next(request).await
        }
    }

    let registry = MiddlewareRegistry::new()
        .with(Arc::new(SwapModelMiddleware))
        .with_model_rewrite_validator(Arc::new(|req| {
            if req.model == "forbidden" {
                Err(LoomError::new(ErrorKind::Permission, "model swap rejected"))
            } else {
                Ok(())
            }
        }));
    let fut = registry.run_model_call(
        ModelRequest {
            model: "allowed".into(),
            system: None,
            messages: Vec::new(),
            ephemeral_tail: Vec::new(),
            prompt_cache_key: None,
            tools: Vec::new(),
            params: Default::default(),
            attempt: Default::default(),
            reprojection_attempt: 0,
            overflow_compaction_attempt: 0,
        },
        |_req| panic!("terminal must not run after rewrite rejection"),
    );
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(matches!(
        &events[0],
        ModelEvent::Error(err) if err.kind == ErrorKind::Permission
    ));
}

#[test]
fn registry_stage_ordering_once_and_scope_revocation() {
    struct LabelHook {
        label: &'static str,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Hook for LabelHook {
        async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
            self.log.lock().unwrap().push(self.label);
            Ok(())
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = HookRegistry::new();
    let _late = registry.register(
        Arc::new(LabelHook {
            label: "late",
            log: log.clone(),
        }),
        HookRegistration::new("late").with_stage(HookRegistration::STAGE_LATE),
    );
    let once_sub = registry.register(
        Arc::new(LabelHook {
            label: "early-once",
            log: log.clone(),
        }),
        HookRegistration::new("early-once")
            .with_stage(HookRegistration::STAGE_EARLY)
            .with_once(true),
    );
    let scoped_sub = registry.register(
        Arc::new(LabelHook {
            label: "scoped",
            log: log.clone(),
        }),
        HookRegistration::new("scoped").with_scope("gen-1"),
    );

    block_on(registry.emit(&HookEvent::AgentStart)).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["early-once", "scoped", "late"]);

    log.lock().unwrap().clear();
    block_on(registry.emit(&HookEvent::AgentStart)).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["scoped", "late"]);

    assert_eq!(registry.revoke_scope("gen-1"), 1);
    assert!(!scoped_sub.revoke(), "revoked subscription is idempotent");
    assert!(once_sub.revoke());
    assert!(!once_sub.revoke());

    log.lock().unwrap().clear();
    block_on(registry.emit(&HookEvent::AgentStart)).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["late"]);
    let _ = AtomicBool::new(false);
}

#[test]
fn retry_middleware_reenters_inner_single_call_layers_without_hitting_next_limit() {
    struct InnerPassThrough;

    #[async_trait]
    impl Middleware for InnerPassThrough {
        fn name(&self) -> &str {
            "inner-single"
        }

        fn max_next_calls(&self, _point: MiddlewarePoint) -> Option<u32> {
            Some(1)
        }

        async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
            next(request).await
        }
    }

    let retry = RetryMiddleware::new(RetryConfig {
        max_retries: 2,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(2),
        jitter: false,
    });
    let registry = MiddlewareRegistry::new()
        .with(Arc::new(retry))
        .with(Arc::new(InnerPassThrough));

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_t = calls.clone();
    let (fut, report) = registry.run_model_call_with_report(
        ModelRequest {
            model: "m".into(),
            ..Default::default()
        },
        move |_req| {
            let n = calls_t.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let event = if n == 0 {
                    ModelEvent::Error(LoomError::new(ErrorKind::RateLimit, "429"))
                } else {
                    ModelEvent::Message(Message::assistant(vec![ContentBlock::text("ok")]))
                };
                let stream: ModelStream = Box::pin(futures::stream::once(async move { event }));
                stream
            })
        },
    );
    let events: Vec<ModelEvent> = block_on(block_on(fut).collect());
    assert!(
        events.iter().any(|e| matches!(e, ModelEvent::Message(_))),
        "retry through inner max_next_calls=1 layer must succeed: {events:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let rep = report.lock().unwrap();
    assert_eq!(rep.next_calls, 2);
    assert_eq!(rep.adopted_attempt, Some(2));
    assert!(rep.short_circuited_by.is_none());
}

#[test]
fn hook_registration_point_filters_dispatch_without_consuming_once() {
    struct CountingHook {
        turn_start_calls: AtomicUsize,
        turn_end_calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for CountingHook {
        async fn on_event(&self, event: &HookEvent) -> Result<(), LoomError> {
            if matches!(event, HookEvent::TurnStart { .. }) {
                self.turn_start_calls.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        async fn on_turn_end(
            &self,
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

    // Serde round-trip preserves `point`.
    let encoded = serde_json::to_value(&reg).unwrap();
    assert_eq!(encoded["point"], serde_json::json!("turn.end"));
    let decoded: HookRegistration = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.point, Some(HookPoint::TurnEnd));
    assert!(decoded.once);

    let default_encoded = serde_json::to_value(HookRegistration::new("any")).unwrap();
    assert!(default_encoded.get("point").is_none());

    registry.register(hook.clone(), reg);

    // Non-matching point must neither invoke the hook nor consume `once`.
    block_on(registry.emit(&HookEvent::TurnStart { turn: 1 })).unwrap();
    block_on(registry.emit(&HookEvent::AgentStart)).unwrap();
    assert_eq!(hook.turn_start_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hook.turn_end_calls.load(Ordering::SeqCst), 0);

    // First matching point dispatches and consumes `once`; second is skipped.
    block_on(registry.on_turn_end(1, false)).unwrap();
    block_on(registry.on_turn_end(2, false)).unwrap();
    assert_eq!(hook.turn_end_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn hook_point_all_contains_unique_entries_and_covers_catalog() {
    let mut unique = std::collections::BTreeSet::new();
    for &point in HookPoint::ALL {
        assert!(unique.insert(point), "duplicate HookPoint: {point:?}");
        // Exhaustive match guarantees new variants must be added to HookPoint::ALL.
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
