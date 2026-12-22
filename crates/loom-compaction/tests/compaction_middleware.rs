use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_testing::ScriptedProvider;
use serde_json::json;

use loom_compaction::{
    CompactionHandler, CompactionMiddleware, TokenEstimator, estimate_request_tokens,
};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, CompactionTrigger, ContentBlock,
    LoomError, Message, Middleware, MiddlewareRegistry, ModelCallNext, ModelEvent, ModelRequest,
    ModelStream,
};

fn run_all(agent: &Agent, context: Vec<Message>, input: &str) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(context, input, cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn sample_request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        system: None,
        messages,
        tools: vec![],
        params: Default::default(),
        cancel: CancellationToken::new(),
    }
}

#[derive(Clone)]
enum HandlerAction {
    Nothing,
    Replace(Vec<Message>),
    Fail,
}

struct TestHandler {
    triggers: Mutex<Vec<CompactionTrigger>>,
    threshold: HandlerAction,
    overflow: HandlerAction,
}

impl TestHandler {
    fn new() -> Self {
        Self {
            triggers: Mutex::new(Vec::new()),
            threshold: HandlerAction::Nothing,
            overflow: HandlerAction::Nothing,
        }
    }

    fn with_threshold(mut self, action: HandlerAction) -> Self {
        self.threshold = action;
        self
    }

    fn with_overflow(mut self, action: HandlerAction) -> Self {
        self.overflow = action;
        self
    }

    fn triggers(&self) -> Vec<CompactionTrigger> {
        self.triggers.lock().unwrap().clone()
    }
}

#[async_trait]
impl CompactionHandler for TestHandler {
    async fn compact(&self, trigger: CompactionTrigger) -> Result<Option<Vec<Message>>, LoomError> {
        self.triggers.lock().unwrap().push(trigger.clone());
        let action = match trigger {
            CompactionTrigger::Threshold { .. } | CompactionTrigger::Manual => &self.threshold,
            CompactionTrigger::Overflow { .. } => &self.overflow,
        };
        match action {
            HandlerAction::Nothing => Ok(None),
            HandlerAction::Replace(messages) => Ok(Some(messages.clone())),
            HandlerAction::Fail => Err(LoomError::session("compaction failed")),
        }
    }
}

fn replacement_messages() -> Vec<Message> {
    vec![Message::user("summary-of-history")]
}

fn message_text(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::MessageEnd { message } if message.role == loom_core::Role::Assistant => Some(
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
}

#[test]
fn context_overflow_classification() {
    let explicit = LoomError::context_overflow("too big");
    assert!(explicit.is_context_overflow());
    assert_eq!(explicit.to_string(), "too big");

    for message in [
        "error code context_length_exceeded",
        "Context Length Exceeded",
        "maximum context length is 200000 tokens",
        "exceeded your CONTEXT WINDOW",
        "Too many tokens in request",
        "prompt is too long: 250000 tokens",
        "input length and `max_tokens` exceed context limit: 200000 > 199000",
        "Request too large for model",
    ] {
        assert!(
            LoomError::provider(message).is_context_overflow(),
            "expected overflow: {message}"
        );
    }

    for message in [
        "rate limit exceeded",
        "internal server error",
        "invalid api key",
        "",
    ] {
        assert!(
            !LoomError::provider(message).is_context_overflow(),
            "expected non-overflow: {message}"
        );
    }

    assert!(!LoomError::tool("context window").is_context_overflow());
    assert!(!LoomError::session("prompt is too long").is_context_overflow());
    assert!(!LoomError::config("context window").is_context_overflow());
    assert!(!LoomError::cancel().is_context_overflow());

    let round_trip: LoomError =
        serde_json::from_str(&serde_json::to_string(&explicit).unwrap()).unwrap();
    assert_eq!(round_trip, explicit);

    let trigger = CompactionTrigger::Overflow { attempt: 2 };
    let json = serde_json::to_value(&trigger).unwrap();
    assert_eq!(json, json!({"type": "overflow", "attempt": 2}));
    let trigger_round_trip: CompactionTrigger = serde_json::from_value(json).unwrap();
    assert_eq!(trigger_round_trip, trigger);
    let threshold = CompactionTrigger::Threshold {
        estimated_tokens: 123,
    };
    assert_eq!(
        serde_json::to_value(&threshold).unwrap(),
        json!({"type": "threshold", "estimated_tokens": 123})
    );
}

#[test]
fn estimate_request_tokens_includes_tool_definitions() {
    let parameters = json!({
        "type": "object",
        "properties": {"q": {"type": "string"}}
    });
    let request = ModelRequest {
        tools: vec![loom_core::ToolDefinition {
            name: "search".into(),
            description: "search docs".into(),
            parameters: parameters.clone(),
        }],
        ..sample_request(vec![])
    };
    let expected_chars = "search".len() + "search docs".len() + parameters.to_string().len();
    assert_eq!(
        estimate_request_tokens(&request),
        expected_chars.div_ceil(4)
    );
}

#[test]
fn estimate_request_tokens_is_monotonic_and_roughly_chars_over_four() {
    let empty = sample_request(vec![]);
    assert_eq!(estimate_request_tokens(&empty), 0);

    let mut with_system = empty.clone();
    with_system.system = Some("abcd".into());
    assert_eq!(estimate_request_tokens(&with_system), 1);

    let mut rounding = empty.clone();
    rounding.system = Some("abcde".into());
    assert_eq!(estimate_request_tokens(&rounding), 2);

    let small = sample_request(vec![Message::user("hi")]);
    let large = sample_request(vec![Message::user("hi ".repeat(400))]);
    assert!(estimate_request_tokens(&large) > estimate_request_tokens(&small));

    let rich = sample_request(vec![Message::assistant(vec![
        ContentBlock::thinking("thinking text"),
        ContentBlock::text("text body"),
        ContentBlock::tool_call("c1", "tool_name", json!({"key": "value"})),
        ContentBlock::tool_result(
            "c1",
            Some("tool_name".into()),
            vec![ContentBlock::text("nested result")],
            false,
        ),
        ContentBlock::hint("a hint"),
        ContentBlock::custom("kind", json!({"a": 1})),
        ContentBlock::image("image/png", "A".repeat(10_000)),
    ])]);
    let rich_tokens = estimate_request_tokens(&rich);
    assert!(rich_tokens > estimate_request_tokens(&small));
    // Media counts as a flat per-kind token budget, so a huge base64 payload
    // contributes the image estimate rather than its encoded length.
    let mut without_image = rich.clone();
    without_image.messages[0].content.pop();
    assert_eq!(
        rich_tokens,
        estimate_request_tokens(&without_image) + loom_compaction::IMAGE_TOKEN_ESTIMATE
    );

    // ToolResult counts its nested content only.
    let result_request = sample_request(vec![Message::tool_results(vec![
        ContentBlock::tool_result(
            "id",
            Some("very-long-tool-name-ignored".into()),
            vec![ContentBlock::text("abcd")],
            false,
        ),
    ])]);
    assert_eq!(estimate_request_tokens(&result_request), 1);
}

#[test]
fn overflow_from_explicit_variant_recovers_through_agent() {
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow(
            "context length exceeded",
        ))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(CompactionMiddleware::new(handler.clone())))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages, replacement_messages());
    assert_ne!(requests[0].messages, replacement_messages());
    let expected_estimate = estimate_request_tokens(&requests[0]);
    assert_eq!(
        handler.triggers(),
        vec![
            CompactionTrigger::Threshold {
                estimated_tokens: expected_estimate
            },
            CompactionTrigger::Overflow { attempt: 1 },
        ]
    );
}

#[test]
fn overflow_from_heuristic_provider_message_recovers_through_agent() {
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::provider(
            "prompt is too long: 250000 tokens > 200000 maximum",
        ))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(CompactionMiddleware::new(handler.clone())))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages, replacement_messages());
    assert_eq!(
        handler.triggers().last(),
        Some(&CompactionTrigger::Overflow { attempt: 1 })
    );
}

#[test]
fn overflow_after_text_delta_is_forwarded_without_retry() {
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            },
            ModelEvent::Error(LoomError::context_overflow("overflow")),
        ],
        vec![ModelEvent::Message(Message::assistant_text("unused"))],
    ]));
    let middleware = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(middleware))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(provider.requests().len(), 1);
    assert!(handler.triggers().is_empty());
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::MessageUpdate { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Error { error } if error.is_context_overflow()
    )));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

#[test]
fn non_overflow_error_is_forwarded_without_handler() {
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::provider("rate limited"))],
        vec![ModelEvent::Message(Message::assistant_text("unused"))],
    ]));
    let middleware = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(middleware))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(provider.requests().len(), 1);
    assert!(handler.triggers().is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Error { error } if *error == LoomError::provider("rate limited")
    )));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

#[test]
fn handler_none_or_err_on_overflow_surfaces_original_error_once() {
    for action in [HandlerAction::Nothing, HandlerAction::Fail] {
        let handler = Arc::new(TestHandler::new().with_overflow(action));
        let original = LoomError::context_overflow("still too big");
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Error(original.clone())],
            vec![ModelEvent::Message(Message::assistant_text("unused"))],
        ]));
        let middleware = CompactionMiddleware::new(handler.clone())
            .with_check_before_call(false)
            .with_max_overflow_retries(3);
        let agent = Agent::builder(provider.clone(), "m")
            .middleware(Arc::new(middleware))
            .build();

        let events = run_all(&agent, vec![], "hi");

        assert_eq!(provider.requests().len(), 1);
        assert_eq!(
            handler.triggers(),
            vec![CompactionTrigger::Overflow { attempt: 1 }]
        );
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Error { error } if *error == original
        )));
        assert_eq!(
            events.last(),
            Some(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Error
            })
        );
    }
}

#[test]
fn overflow_retries_are_bounded() {
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("overflow 1"))],
        vec![ModelEvent::Error(LoomError::context_overflow("overflow 2"))],
        vec![ModelEvent::Error(LoomError::context_overflow("overflow 3"))],
        vec![ModelEvent::Error(LoomError::context_overflow("overflow 4"))],
    ]));
    let middleware = CompactionMiddleware::new(handler.clone())
        .with_check_before_call(false)
        .with_max_overflow_retries(2);
    assert_eq!(middleware.max_overflow_retries(), 2);
    assert!(!middleware.check_before_call());
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(middleware))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(provider.requests().len(), 3);
    assert_eq!(
        handler.triggers(),
        vec![
            CompactionTrigger::Overflow { attempt: 1 },
            CompactionTrigger::Overflow { attempt: 2 },
        ]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Error { error } if *error == LoomError::context_overflow("overflow 3")
    )));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );

    // Zero retries means the first overflow surfaces immediately.
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("no retry"))],
        vec![ModelEvent::Message(Message::assistant_text("unused"))],
    ]));
    let middleware = CompactionMiddleware::new(handler.clone())
        .with_check_before_call(false)
        .with_max_overflow_retries(0);
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(middleware))
        .build();
    let events = run_all(&agent, vec![], "hi");
    assert_eq!(provider.requests().len(), 1);
    assert!(handler.triggers().is_empty());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

#[test]
fn check_before_call_disabled_skips_threshold_trigger() {
    let handler =
        Arc::new(TestHandler::new().with_threshold(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let middleware = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
    assert!(!middleware.check_before_call());
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(middleware))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert!(handler.triggers().is_empty());
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, vec![Message::user("hi")]);
}

#[test]
fn pre_check_replaces_messages_but_keeps_other_request_fields() {
    let handler =
        Arc::new(TestHandler::new().with_threshold(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let middleware = CompactionMiddleware::new(handler.clone());
    assert!(middleware.check_before_call());
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(middleware))
        .build();

    let events = run_all(&agent, vec![Message::user("earlier")], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, replacement_messages());
    assert_eq!(requests[0].model, "m");
    assert_eq!(
        handler.triggers(),
        vec![CompactionTrigger::Threshold {
            estimated_tokens: estimate_request_tokens(&sample_request(vec![
                Message::user("earlier"),
                Message::user("hi"),
            ]))
        }]
    );
}

struct RetryOnErrorMiddleware;

#[async_trait]
impl Middleware for RetryOnErrorMiddleware {
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        // Clone the next handle before consuming one copy to prove both
        // cloning and repeated invocation work through the chain.
        let retry = next.clone();
        let first: Vec<ModelEvent> = next(request.clone()).await.collect().await;
        if first
            .iter()
            .any(|event| matches!(event, ModelEvent::Error(_)))
        {
            retry(request).await
        } else {
            futures::stream::iter(first).boxed()
        }
    }
}

#[test]
fn middleware_can_clone_and_invoke_next_repeatedly() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::provider("transient"))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(RetryOnErrorMiddleware))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let text = events.iter().find_map(message_text);
    assert_eq!(text.as_deref(), Some("recovered"));
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].messages, requests[1].messages);
}

struct RewriteModelMiddleware;

#[async_trait]
impl Middleware for RewriteModelMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        request.model = "rewritten".into();
        next(request).await
    }
}

#[test]
fn compaction_middleware_composes_with_other_middleware() {
    let handler =
        Arc::new(TestHandler::new().with_overflow(HandlerAction::Replace(replacement_messages())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow("overflow"))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(RewriteModelMiddleware));
    registry.add(Arc::new(
        CompactionMiddleware::new(handler.clone()).with_check_before_call(false),
    ));
    let agent = Agent::builder(provider.clone(), "m")
        .middlewares(registry)
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, "rewritten");
    assert_eq!(requests[1].model, "rewritten");
    assert_eq!(requests[1].messages, replacement_messages());
}

struct FixedEstimator(usize);

impl TokenEstimator for FixedEstimator {
    fn estimate_request_tokens(&self, _request: &ModelRequest) -> usize {
        self.0
    }
}

#[test]
fn compaction_middleware_uses_injected_token_estimator() {
    let handler = Arc::new(TestHandler::new());
    let middleware =
        CompactionMiddleware::new(handler.clone()).with_estimator(Arc::new(FixedEstimator(4321)));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(middleware))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(
        handler.triggers(),
        vec![CompactionTrigger::Threshold {
            estimated_tokens: 4321
        }]
    );
}

#[test]
fn retry_over_compaction_retains_context_replaced_and_updates_agent_transcript() {
    use async_trait::async_trait;
    use loom_core::{ErrorKind, RetryConfig, RetryMiddleware, Tool, ToolContext, ToolResult};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct OnceCompactHandler {
        compacted: AtomicBool,
        replacement: Vec<Message>,
    }

    #[async_trait]
    impl CompactionHandler for OnceCompactHandler {
        async fn compact(
            &self,
            _trigger: CompactionTrigger,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            if self.compacted.swap(true, Ordering::SeqCst) {
                Ok(None)
            } else {
                Ok(Some(self.replacement.clone()))
            }
        }
    }

    struct NoopTool;

    #[async_trait]
    impl Tool for NoopTool {
        fn name(&self) -> &str {
            "ping"
        }

        fn description(&self) -> &str {
            "ping"
        }

        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("pong")
        }
    }

    let compacted = vec![Message::user("summary-of-old"), Message::user("recent")];
    let handler = Arc::new(OnceCompactHandler {
        compacted: AtomicBool::new(false),
        replacement: compacted.clone(),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::RateLimit,
            "slow down",
        ))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "ping", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(RetryMiddleware::new(
        RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(5)).with_jitter(false),
    )));
    registry.add(Arc::new(CompactionMiddleware::new(handler)));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(NoopTool))
        .middlewares(registry)
        .build();

    let events = run_all(&agent, vec![Message::user("old")], "recent");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].messages, compacted);
    assert_eq!(requests[1].messages, compacted);
    assert_eq!(requests[2].messages[..2], compacted[..]);
    assert_eq!(requests[2].messages.len(), 4);
}
