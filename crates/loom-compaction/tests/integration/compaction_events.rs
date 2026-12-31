use loom_testing::ScriptedProvider;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::json;

use loom_compaction::{
    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, CompactionHandler, CompactionMiddleware,
    CompactionRequest, FILE_TOKEN_ESTIMATE, IMAGE_TOKEN_ESTIMATE, VIDEO_TOKEN_ESTIMATE,
    estimate_request_tokens, media_token_estimate,
};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, CompactionOutcome, CompactionTrigger,
    ContentBlock, ExecutionControl, ExecutionRef, LoomError, MediaKind, MediaSource, Message,
    Middleware, MiddlewareContext, MiddlewarePoint, ModelEvent, ModelRequest, ModelStream, Next,
    RetryOutcome, Role, Tool, ToolContext, ToolResult,
};

struct EchoTool;

enum Behavior {
    Replace(Vec<Message>),
    Nothing,
    Fail(LoomError),
}

struct ScriptedHandler {
    behaviors: Mutex<VecDeque<Behavior>>,
    triggers: Mutex<Vec<CompactionTrigger>>,
}

impl ScriptedHandler {
    fn new(behaviors: Vec<Behavior>) -> Arc<Self> {
        Arc::new(Self {
            behaviors: Mutex::new(VecDeque::from(behaviors)),
            triggers: Mutex::new(Vec::new()),
        })
    }

    fn triggers(&self) -> Vec<CompactionTrigger> {
        self.triggers.lock().unwrap().clone()
    }
}

#[async_trait]
impl CompactionHandler for ScriptedHandler {
    async fn compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        self.triggers.lock().unwrap().push(request.trigger);
        match self.behaviors.lock().unwrap().pop_front() {
            Some(Behavior::Replace(messages)) => Ok(Some(messages)),
            Some(Behavior::Nothing) => Ok(None),
            Some(Behavior::Fail(error)) => Err(error),
            None => Ok(None),
        }
    }
}

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        system: None,
        messages,
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn make_next(
    responses: Vec<Vec<ModelEvent>>,
    seen: Arc<Mutex<Vec<ModelRequest>>>,
) -> Next<ModelRequest, ModelStream> {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    Next::new(
        MiddlewarePoint::ModelCall,
        "compaction",
        16,
        move |req: ModelRequest| {
            seen.lock().unwrap().push(req);
            let events = queue.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(async move { futures::stream::iter(events).boxed() })
        },
    )
}

fn run_middleware(
    middleware: &CompactionMiddleware,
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
fn triggers_and_outcomes_serialize_snake_case() {
    let manual = serde_json::to_value(CompactionTrigger::Manual).unwrap();
    assert_eq!(manual, json!({"type": "manual"}));
    let back: CompactionTrigger = serde_json::from_value(manual).unwrap();
    assert_eq!(back, CompactionTrigger::Manual);

    let threshold = CompactionTrigger::Threshold {
        estimated_tokens: 42,
    };
    assert_eq!(
        serde_json::to_value(&threshold).unwrap(),
        json!({"type": "threshold", "estimated_tokens": 42})
    );
    let back: CompactionTrigger =
        serde_json::from_value(serde_json::to_value(&threshold).unwrap()).unwrap();
    assert_eq!(back, threshold);

    let overflow = CompactionTrigger::Overflow { attempt: 2 };
    assert_eq!(
        serde_json::to_value(&overflow).unwrap(),
        json!({"type": "overflow", "attempt": 2})
    );

    for (outcome, expected) in [
        (CompactionOutcome::Compacted, "compacted"),
        (CompactionOutcome::Skipped, "skipped"),
        (CompactionOutcome::Failed, "failed"),
    ] {
        assert_eq!(serde_json::to_value(outcome).unwrap(), json!(expected));
    }
    for (outcome, expected) in [
        (RetryOutcome::Succeeded, "succeeded"),
        (RetryOutcome::Exhausted, "exhausted"),
        (RetryOutcome::Cancelled, "cancelled"),
    ] {
        assert_eq!(serde_json::to_value(outcome).unwrap(), json!(expected));
    }
}

#[test]
fn proactive_threshold_compaction_emits_start_end_and_replaces_messages_without_bypassing_pipeline()
{
    let summary = vec![Message::user("summary")];
    let handler = ScriptedHandler::new(vec![Behavior::Replace(summary.clone())]);
    let middleware = CompactionMiddleware::new(handler.clone());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let next = make_next(
        vec![vec![ModelEvent::Message(Message::assistant_text("ok"))]],
        seen.clone(),
    );

    let events = run_middleware(&middleware, request(vec![Message::user("hello")]), next);
    let expected_trigger = CompactionTrigger::Threshold {
        estimated_tokens: 2,
    };
    assert_eq!(
        events,
        vec![
            ModelEvent::CompactionStart {
                trigger: expected_trigger.clone(),
            },
            ModelEvent::CompactionEnd {
                trigger: expected_trigger.clone(),
                outcome: CompactionOutcome::Compacted,
                error: None,
            },
            ModelEvent::ContextReplaced {
                messages: summary.clone(),
            },
        ]
    );
    assert_eq!(handler.triggers(), vec![expected_trigger]);
    // CompactionMiddleware must return cleanly so Agent re-projects the
    // compacted transcript through hooks and outer middleware rather than
    // calling `next` directly with raw replacement messages.
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn proactive_threshold_skip_and_failure_still_forward_request() {
    let handler = ScriptedHandler::new(vec![Behavior::Nothing]);
    let middleware = CompactionMiddleware::new(handler.clone());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let next = make_next(
        vec![vec![ModelEvent::Message(Message::assistant_text("ok"))]],
        seen.clone(),
    );
    let events = run_middleware(&middleware, request(vec![Message::user("hello")]), next);
    assert!(matches!(
        &events[0],
        ModelEvent::CompactionStart {
            trigger: CompactionTrigger::Threshold { .. }
        }
    ));
    assert_eq!(
        events[1],
        ModelEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 2
            },
            outcome: CompactionOutcome::Skipped,
            error: None,
        }
    );
    assert!(matches!(events[2], ModelEvent::Message(_)));
    assert_eq!(
        seen.lock().unwrap()[0].messages,
        vec![Message::user("hello")]
    );

    let handler_error = LoomError::config("handler broke");
    let handler = ScriptedHandler::new(vec![Behavior::Fail(handler_error.clone())]);
    let middleware = CompactionMiddleware::new(handler.clone());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let next = make_next(
        vec![vec![ModelEvent::Message(Message::assistant_text("ok"))]],
        seen.clone(),
    );
    let events = run_middleware(&middleware, request(vec![Message::user("hello")]), next);
    assert_eq!(
        events[1],
        ModelEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 2
            },
            outcome: CompactionOutcome::Failed,
            error: Some(handler_error),
        }
    );
    // A failing proactive check does not block the model call.
    assert!(matches!(events[2], ModelEvent::Message(_)));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn overflow_compaction_compacts_and_signals_reprojection_without_bypassing_pipeline() {
    let summary = vec![Message::user("summary")];
    let handler = ScriptedHandler::new(vec![Behavior::Replace(summary.clone())]);
    let middleware = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let next = make_next(
        vec![
            vec![ModelEvent::Error(LoomError::context_overflow("too long"))],
            vec![ModelEvent::Message(Message::assistant_text("done"))],
        ],
        seen.clone(),
    );
    let events = run_middleware(&middleware, request(vec![Message::user("huge")]), next);
    let trigger = CompactionTrigger::Overflow { attempt: 1 };
    assert_eq!(
        events,
        vec![
            ModelEvent::CompactionStart {
                trigger: trigger.clone(),
            },
            ModelEvent::CompactionEnd {
                trigger: trigger.clone(),
                outcome: CompactionOutcome::Compacted,
                error: None,
            },
            ModelEvent::ContextReplaced {
                messages: summary.clone(),
            },
        ]
    );
    assert_eq!(handler.triggers(), vec![trigger]);
    // Only the overflowing attempt reached `next`; the retry must re-enter
    // through Agent's full projection pipeline.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].messages, vec![Message::user("huge")]);
}

#[test]
fn overflow_compaction_skip_and_failure_forward_original_error() {
    let overflow = LoomError::context_overflow("too long");

    let handler = ScriptedHandler::new(vec![Behavior::Nothing]);
    let middleware = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let next = make_next(
        vec![vec![ModelEvent::Error(overflow.clone())]],
        seen.clone(),
    );
    let events = run_middleware(&middleware, request(vec![Message::user("huge")]), next);
    let trigger = CompactionTrigger::Overflow { attempt: 1 };
    assert_eq!(
        events,
        vec![
            ModelEvent::CompactionStart {
                trigger: trigger.clone(),
            },
            ModelEvent::CompactionEnd {
                trigger: trigger.clone(),
                outcome: CompactionOutcome::Skipped,
                error: None,
            },
            ModelEvent::Error(overflow.clone()),
        ]
    );
    assert_eq!(seen.lock().unwrap().len(), 1);

    let handler_error = LoomError::config("handler broke");
    let handler = ScriptedHandler::new(vec![Behavior::Fail(handler_error.clone())]);
    let middleware = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let next = make_next(
        vec![vec![ModelEvent::Error(overflow.clone())]],
        seen.clone(),
    );
    let events = run_middleware(&middleware, request(vec![Message::user("huge")]), next);
    assert_eq!(
        events,
        vec![
            ModelEvent::CompactionStart {
                trigger: trigger.clone(),
            },
            ModelEvent::CompactionEnd {
                trigger,
                outcome: CompactionOutcome::Failed,
                error: Some(handler_error),
            },
            ModelEvent::Error(overflow),
        ]
    );
}

#[test]
fn compaction_events_map_through_agent() {
    let summary = vec![Message::user("summary")];
    let handler = ScriptedHandler::new(vec![Behavior::Replace(summary.clone())]);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("too long"))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(
            CompactionMiddleware::new(handler).with_check_before_call(false),
        ))
        .build();
    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "hi", cancel).unwrap().0.collect());
    let trigger = CompactionTrigger::Overflow { attempt: 1 };
    assert!(events.contains(&AgentEvent::CompactionStart {
        trigger: trigger.clone(),
    }));
    assert!(events.contains(&AgentEvent::CompactionEnd {
        trigger: trigger.clone(),
        outcome: CompactionOutcome::Compacted,
        error: None,
    }));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(provider.requests()[1].messages, summary);
}

#[test]
fn media_token_estimates_are_flat_per_kind() {
    assert_eq!(
        media_token_estimate(&MediaKind::Image),
        IMAGE_TOKEN_ESTIMATE
    );
    assert_eq!(
        media_token_estimate(&MediaKind::Audio),
        AUDIO_TOKEN_ESTIMATE
    );
    assert_eq!(
        media_token_estimate(&MediaKind::Video),
        VIDEO_TOKEN_ESTIMATE
    );
    assert_eq!(media_token_estimate(&MediaKind::File), FILE_TOKEN_ESTIMATE);

    let text_only = request(vec![Message::user("hello")]);
    let base = estimate_request_tokens(&text_only);
    for (kind, estimate) in [
        (MediaKind::Image, IMAGE_TOKEN_ESTIMATE),
        (MediaKind::Audio, AUDIO_TOKEN_ESTIMATE),
        (MediaKind::Video, VIDEO_TOKEN_ESTIMATE),
        (MediaKind::File, FILE_TOKEN_ESTIMATE),
    ] {
        // Huge base64 payloads must not inflate the estimate beyond the flat
        // per-kind budget.
        let with_media = request(vec![Message::new(
            loom_core::Role::User,
            vec![
                ContentBlock::text("hello"),
                ContentBlock::media(
                    kind,
                    "application/octet-stream",
                    MediaSource::Base64 {
                        data: "A".repeat(100_000),
                    },
                ),
            ],
        )]);
        let tokens = estimate_request_tokens(&with_media);
        assert_eq!(tokens, base + estimate, "{kind:?}");
        assert_eq!(
            estimate * CHARS_PER_TOKEN_ESTIMATE / CHARS_PER_TOKEN_ESTIMATE,
            estimate
        );
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echo tool"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("tool output")
    }
}

#[test]
fn overflow_compaction_replaces_agent_working_transcript_for_later_turns() {
    let summary = vec![Message::user("summary")];
    let handler = ScriptedHandler::new(vec![Behavior::Replace(summary.clone())]);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("too long"))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::ToolCall {
                id: "c1".into(),
                name: "echo".into(),
                arguments: json!({}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(EchoTool))
        .middleware(Arc::new(
            CompactionMiddleware::new(handler).with_check_before_call(false),
        ))
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(
                vec![Message::user("old one"), Message::user("old two")],
                "hi",
                CancellationToken::new(),
            )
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
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].messages, summary);
    // The second turn after the tool result must continue from the compacted
    // transcript, not the pre-compaction messages that were replaced.
    let second_turn = &requests[2].messages;
    assert_eq!(second_turn.len(), 3, "{second_turn:?}");
    assert_eq!(second_turn[0], summary[0]);
    assert_eq!(second_turn[1].role, Role::Assistant);
    assert_eq!(second_turn[2].role, Role::Tool);
    assert!(!second_turn.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("old")))
    }));
}

#[test]
fn below_threshold_precheck_suppresses_compaction_notices() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BelowThresholdHandler {
        compact_calls: AtomicUsize,
    }

    #[async_trait]
    impl CompactionHandler for BelowThresholdHandler {
        async fn compact(
            &self,
            _request: CompactionRequest<'_>,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            self.compact_calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        fn should_compact_threshold(&self, _estimated_tokens: usize) -> bool {
            false
        }
    }

    let handler = Arc::new(BelowThresholdHandler {
        compact_calls: AtomicUsize::new(0),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(CompactionMiddleware::new(handler.clone())))
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(handler.compact_calls.load(Ordering::SeqCst), 0);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AgentEvent::CompactionStart { .. } | AgentEvent::CompactionEnd { .. }
        )),
        "below-threshold turn must not emit compaction notices: {events:?}"
    );
}
