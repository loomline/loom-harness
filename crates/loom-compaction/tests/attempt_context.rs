//! Tests verifying `ModelAttemptContext` lineage and cancellation propagation
//! through `CompactionMiddleware`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::error::LoomError;
use loom_core::event::{CompactionOutcome, CompactionTrigger, ModelEvent};
use loom_core::execution::{Deadline, ExecutionRef, ModelAttemptContext, TraceContext};
use loom_core::message::Message;
use loom_core::middleware::Middleware;
use loom_core::provider::{ModelRequest, ModelStream};
use loom_core::{CancellationToken, ModelProvider};

struct RecordingCompactionHandler {
    result: Option<Vec<Message>>,
    observed_cancelled: Mutex<Vec<(CompactionTrigger, bool)>>,
}

impl RecordingCompactionHandler {
    fn new(result: Option<Vec<Message>>) -> Self {
        Self {
            result,
            observed_cancelled: Mutex::new(Vec::new()),
        }
    }

    fn observed(&self) -> Vec<(CompactionTrigger, bool)> {
        self.observed_cancelled.lock().unwrap().clone()
    }
}

#[async_trait]
impl CompactionHandler for RecordingCompactionHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        panic!("CompactionMiddleware must call compact_with_cancel");
    }

    async fn compact_with_cancel(
        &self,
        trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        self.observed_cancelled
            .lock()
            .unwrap()
            .push((trigger, cancel.is_cancelled()));
        Ok(self.result.clone())
    }
}

fn sample_attempt(cancel: CancellationToken) -> ModelAttemptContext {
    let mut trace = TraceContext::new()
        .with_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
        .unwrap();
    trace.insert_baggage("tenant", "secondary-host").unwrap();
    let exec = ExecutionRef::new("sess-1", "agent-1", "inv-7").with_branch(Some("main"));
    ModelAttemptContext::new(exec, "inv-7-model-1", 2, cancel)
        .with_deadline(Deadline::from_duration(Duration::from_secs(30)))
        .with_trace(trace)
}

#[test]
fn compaction_middleware_preserves_attempt_context_when_forwarding() {
    futures::executor::block_on(async {
        let handler = Arc::new(RecordingCompactionHandler::new(None));
        let mw = CompactionMiddleware::new(handler.clone());
        let cancel = CancellationToken::new();
        let expected = sample_attempt(cancel.clone());
        let request = ModelRequest {
            model: "m".into(),
            messages: vec![Message::user("hello")],
            attempt: expected.clone(),
            ..Default::default()
        };

        let captured = Arc::new(Mutex::new(None));
        let captured_slot = captured.clone();
        let next = loom_core::Next::new(
            loom_core::MiddlewarePoint::ModelCall,
            "compaction",
            16,
            move |req: ModelRequest| {
                let captured_slot = captured_slot.clone();
                Box::pin(async move {
                    *captured_slot.lock().unwrap() = Some(req.attempt.clone());
                    let stream: ModelStream =
                        Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                            Message::assistant_text("ok"),
                        )]));
                    stream
                })
            },
        );

        let exec = loom_core::ExecutionRef::new("t", "a", "i");
        let ctrl = loom_core::ExecutionControl::new(expected.cancel.clone());
        let ctx = loom_core::MiddlewareContext::new(
            &exec,
            &ctrl,
            Some(&expected),
            loom_core::MiddlewarePoint::ModelCall,
            16,
        );
        let events: Vec<ModelEvent> = mw.model_call(&ctx, request, next).await.collect().await;
        assert!(events.iter().any(|e| matches!(
            e,
            ModelEvent::CompactionEnd {
                outcome: CompactionOutcome::Skipped,
                ..
            }
        )));

        let seen = captured.lock().unwrap().clone().expect("forwarded attempt");
        assert_eq!(seen.execution, expected.execution);
        assert_eq!(seen.model_call_id, expected.model_call_id);
        assert_eq!(seen.attempt, expected.attempt);
        assert!(seen.cancel.same_token(&expected.cancel));
        assert_eq!(seen.deadline, expected.deadline);
        assert_eq!(seen.trace, expected.trace);

        let recorded = handler.observed();
        assert_eq!(recorded.len(), 1);
        assert!(matches!(recorded[0].0, CompactionTrigger::Threshold { .. }));
        assert!(!recorded[0].1);
    });
}

#[test]
fn compaction_middleware_propagates_cancel_on_overflow_recovery() {
    futures::executor::block_on(async {
        let handler = Arc::new(RecordingCompactionHandler::new(Some(vec![Message::user(
            "compacted",
        )])));
        let mw = CompactionMiddleware::new(handler.clone()).with_check_before_call(false);
        let cancel = CancellationToken::new();
        let attempt = sample_attempt(cancel.clone());
        let request = ModelRequest {
            model: "m".into(),
            messages: vec![Message::user("big")],
            attempt,
            ..Default::default()
        };

        let cancel_trigger = cancel.clone();
        let next = loom_core::Next::new(
            loom_core::MiddlewarePoint::ModelCall,
            "compaction",
            16,
            move |_req: ModelRequest| {
                let cancel_trigger = cancel_trigger.clone();
                Box::pin(async move {
                    cancel_trigger.cancel();
                    let stream: ModelStream =
                        Box::pin(futures::stream::iter(vec![ModelEvent::Error(
                            LoomError::context_overflow("too large"),
                        )]));
                    stream
                })
            },
        );

        let attempt_ref = request.attempt.clone();
        let exec = loom_core::ExecutionRef::new("t", "a", "i");
        let ctrl = loom_core::ExecutionControl::new(cancel.clone());
        let ctx = loom_core::MiddlewareContext::new(
            &exec,
            &ctrl,
            Some(&attempt_ref),
            loom_core::MiddlewarePoint::ModelCall,
            16,
        );
        let events: Vec<ModelEvent> = mw.model_call(&ctx, request, next).await.collect().await;
        assert!(events.iter().any(|e| matches!(
            e,
            ModelEvent::Error(err) if err.kind == loom_core::ErrorKind::Cancelled
        )));
        let recorded = handler.observed();
        assert_eq!(recorded.len(), 1);
        assert!(matches!(
            recorded[0].0,
            CompactionTrigger::Overflow { attempt: 1 }
        ));
        assert!(
            recorded[0].1,
            "overflow handler must observe request.attempt.cancel"
        );
    });
}

struct ReprojectingProvider {
    attempts: Arc<Mutex<Vec<ModelAttemptContext>>>,
}

impl ModelProvider for ReprojectingProvider {
    fn name(&self) -> &str {
        "reprojecting"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut seen = self.attempts.lock().unwrap();
        seen.push(request.attempt.clone());
        let call_num = seen.len();
        drop(seen);
        let events = if call_num == 1 {
            vec![ModelEvent::Error(LoomError::context_overflow("overflow"))]
        } else {
            vec![ModelEvent::Message(Message::assistant_text("recovered"))]
        };
        Box::pin(futures::stream::iter(events))
    }
}

#[test]
fn attempt_context_lineage_survives_compaction_reprojection() {
    futures::executor::block_on(async {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(ReprojectingProvider {
            attempts: attempts.clone(),
        });
        let handler = Arc::new(RecordingCompactionHandler::new(Some(vec![Message::user(
            "summary",
        )])));
        let mw = Arc::new(CompactionMiddleware::new(handler).with_check_before_call(false));

        let cancel = CancellationToken::new();
        let mut trace = TraceContext::new()
            .with_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
            .unwrap();
        trace.insert_baggage("origin", "test").unwrap();
        let deadline = Deadline::from_duration(Duration::from_secs(60));
        let mut control = loom_core::execution::ExecutionControl::new(cancel.clone());
        control.deadline = deadline;
        control.trace = trace.clone();
        let identity = loom_core::execution::InvocationIdentity::root(
            "sess-42",
            "agent-x",
            "inv-9",
            loom_core::execution::ExecutionTrigger::UserInput,
        )
        .with_branch(Some("main"));
        let invocation = loom_core::execution::InvocationContext::new(
            identity,
            control,
            Arc::new(loom_core::execution::NoopExecutionServices),
            Arc::new(loom_core::execution::NoopStateAccessor),
            loom_core::AgentInput::default(),
        );

        let agent = loom_core::Agent::builder(provider, "m")
            .invocation_context(invocation)
            .middleware(mw)
            .build();

        let (mut run, _) = agent
            .start(Vec::new(), loom_core::AgentInput::text("hi"), cancel)
            .unwrap();
        let mut ended = None;
        while let Some(ev) = run.next().await {
            if let loom_core::AgentEvent::AgentEnd { reason } = ev {
                ended = Some(reason);
            }
        }
        assert_eq!(ended, Some(loom_core::AgentEndReason::Completed));

        let recorded = attempts.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].execution.session_id, "sess-42");
        assert_eq!(recorded[0].execution.invocation_id, "inv-9");
        assert_eq!(recorded[0].execution.branch_id.as_deref(), Some("main"));
        assert_eq!(recorded[1].execution, recorded[0].execution);
        assert_eq!(recorded[1].model_call_id, recorded[0].model_call_id);
        assert_eq!(recorded[1].attempt, recorded[0].attempt + 1);
        assert_eq!(recorded[1].deadline, deadline);
        assert_eq!(recorded[1].trace, trace);
    });
}
