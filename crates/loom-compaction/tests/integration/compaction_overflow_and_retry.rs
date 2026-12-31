//! Regression tests for `CompactionMiddleware` overflow lifecycle scanning and
//! outer `RetryMiddleware` proactive-compaction idempotency.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_compaction::{CompactionHandler, CompactionMiddleware, CompactionRequest};
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, CompactionTrigger, ContentBlock,
    ErrorKind, LoomError, Message, Middleware, MiddlewareContext, MiddlewareRegistry, ModelEvent,
    ModelRequest, ModelStream, Next, RetryConfig, RetryMiddleware, RetryOutcome, Role,
};
use loom_testing::ScriptedProvider;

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

fn assistant_text_from_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::MessageEnd { message } if message.role == Role::Assistant => Some(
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

struct RecordingHandler {
    triggers: Mutex<Vec<CompactionTrigger>>,
    overflow_replacement: Option<Vec<Message>>,
}

impl RecordingHandler {
    fn new(overflow_replacement: Option<Vec<Message>>) -> Self {
        Self {
            triggers: Mutex::new(Vec::new()),
            overflow_replacement,
        }
    }

    fn triggers(&self) -> Vec<CompactionTrigger> {
        self.triggers.lock().unwrap().clone()
    }
}

#[async_trait]
impl CompactionHandler for RecordingHandler {
    async fn compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        self.triggers.lock().unwrap().push(request.trigger.clone());
        match request.trigger {
            CompactionTrigger::Overflow { .. } => Ok(self.overflow_replacement.clone()),
            CompactionTrigger::Threshold { .. } | CompactionTrigger::Manual => Ok(None),
        }
    }
}

#[test]
fn overflow_recovery_scans_past_leading_non_content_lifecycle_events() {
    struct LeadingLifecycleMiddleware;

    #[async_trait]
    impl Middleware for LeadingLifecycleMiddleware {
        async fn model_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            request: ModelRequest,
            next: Next<ModelRequest, ModelStream>,
        ) -> ModelStream {
            let mut inner = next.call(request).await.unwrap();
            Box::pin(async_stream::stream! {
                yield ModelEvent::RetryStart {
                    attempt: 1,
                    delay_ms: 0,
                    reason: LoomError::provider("inner probe notice"),
                };
                yield ModelEvent::RetryEnd {
                    attempt: 1,
                    outcome: RetryOutcome::Exhausted,
                };
                while let Some(event) = inner.next().await {
                    yield event;
                }
            })
        }
    }

    let replacement = vec![Message::user("summary-of-history")];
    let handler = Arc::new(RecordingHandler::new(Some(replacement.clone())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow(
            "context length exceeded after lifecycle notices",
        ))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(
        CompactionMiddleware::new(handler.clone()).with_check_before_call(false),
    ));
    registry.add(Arc::new(LeadingLifecycleMiddleware));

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
    assert_eq!(requests[1].messages, replacement);
    assert_eq!(
        handler.triggers(),
        vec![CompactionTrigger::Overflow { attempt: 1 }]
    );
    assert_eq!(
        events.iter().find_map(assistant_text_from_event).as_deref(),
        Some("recovered")
    );
}

#[test]
fn retry_wrapping_compaction_does_not_retrigger_proactive_compaction_on_transient_retry() {
    let handler = Arc::new(RecordingHandler::new(None));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::RateLimit,
            "temporary rate limit",
        ))],
        vec![ModelEvent::Message(Message::assistant_text("succeeded"))],
    ]));
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(RetryMiddleware::new(
        RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(5)).with_jitter(false),
    )));
    registry.add(Arc::new(CompactionMiddleware::new(handler.clone())));

    let agent = Agent::builder(provider.clone(), "m")
        .middlewares(registry)
        .build();

    let events = run_all(&agent, vec![], "hello");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 2);
    let threshold_triggers: Vec<_> = handler
        .triggers()
        .into_iter()
        .filter(|t| matches!(t, CompactionTrigger::Threshold { .. }))
        .collect();
    assert_eq!(
        threshold_triggers.len(),
        1,
        "retry attempts under RetryMiddleware must not re-enter proactive compaction: {threshold_triggers:?}"
    );
}

#[test]
fn leading_thinking_delta_and_tool_call_start_disarm_overflow_recovery() {
    for (label, leading_event) in [
        (
            "thinking_delta",
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: "reasoning".to_string(),
            },
        ),
        (
            "tool_call_start",
            ModelEvent::ToolCallStart {
                index: 0,
                id: "call-1".to_string(),
                name: "lookup".to_string(),
            },
        ),
    ] {
        let handler = Arc::new(RecordingHandler::new(Some(vec![Message::user(
            "should-not-compact",
        )])));
        let provider = Arc::new(ScriptedProvider::new(vec![vec![
            leading_event,
            ModelEvent::Error(LoomError::context_overflow("overflow after content")),
        ]]));
        let mut registry = MiddlewareRegistry::new();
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
                reason: AgentEndReason::Error
            }),
            "{label}: overflow after emitted content must fail the run"
        );
        assert!(
            handler.triggers().is_empty(),
            "{label}: content before overflow must disarm compaction recovery: {:?}",
            handler.triggers()
        );
        assert_eq!(provider.requests().len(), 1, "{label}");
    }
}

#[test]
fn context_replaced_reprojection_resets_retry_attempt_to_zero_after_transient_retry() {
    let replacement = vec![Message::user("compacted-history")];
    let handler = Arc::new(RecordingHandler::new(Some(replacement.clone())));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::new(
            ErrorKind::RateLimit,
            "transient rate limit",
        ))],
        vec![ModelEvent::Error(LoomError::context_overflow(
            "context overflow on retry attempt",
        ))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(RetryMiddleware::new(
        RetryConfig::new(2, Duration::from_millis(1), Duration::from_millis(5)).with_jitter(false),
    )));
    registry.add(Arc::new(CompactionMiddleware::new(handler.clone())));

    let agent = Agent::builder(provider.clone(), "m")
        .middlewares(registry)
        .build();

    let events = run_all(&agent, vec![], "hello");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].retry_attempt, 0);
    assert_eq!(requests[1].retry_attempt, 1);
    assert_eq!(
        requests[2].retry_attempt, 0,
        "ContextReplaced re-projection must reset retry_attempt to 0"
    );
    assert_eq!(requests[2].reprojection_attempt, 1);
    assert_eq!(requests[2].messages, replacement);
    assert_eq!(
        events.iter().find_map(assistant_text_from_event).as_deref(),
        Some("recovered")
    );
}
