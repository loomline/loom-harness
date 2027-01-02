use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Event, Metadata, Subscriber};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ExecutionControl, Hook,
    HookRegistry, InvocationContext, InvocationIdentity, LoomError, Message, ModelEvent,
    ModelProvider, ModelRequest, ModelStream, NoopExecutionServices, NoopStateAccessor,
    ReadonlyContext, TIMING_TARGET, Tool, ToolCallPayload, ToolContext, ToolGate, ToolResult,
};
use loom_testing::ScriptedProvider;

#[derive(Debug, Clone, Default)]
struct CapturedTiming {
    turn: Option<u64>,
    session_id: Option<String>,
    invocation_id: Option<String>,
    ttft_ms: Option<u64>,
    stream_ms: Option<u64>,
    preflight_ms: Option<u64>,
    tool_exec_ms: Option<u64>,
    session_io_ms: Option<u64>,
}

impl Visit for CapturedTiming {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "turn" => self.turn = Some(value),
            "ttft_ms" => self.ttft_ms = Some(value),
            "stream_ms" => self.stream_ms = Some(value),
            "preflight_ms" => self.preflight_ms = Some(value),
            "tool_exec_ms" => self.tool_exec_ms = Some(value),
            "session_io_ms" => self.session_io_ms = Some(value),
            _ => {}
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(v) = u64::try_from(value) {
            self.record_u64(field, v);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "session_id" => self.session_id = Some(value.to_string()),
            "invocation_id" => self.invocation_id = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "session_id" => {
                self.session_id = Some(format!("{value:?}").trim_matches('"').to_string());
            }
            "invocation_id" => {
                self.invocation_id = Some(format!("{value:?}").trim_matches('"').to_string());
            }
            _ => {}
        }
    }
}

struct TimingCollector {
    next_id: AtomicU64,
    invocation_id: String,
    events: Mutex<Vec<CapturedTiming>>,
    spans: Mutex<HashMap<u64, String>>,
}

impl TimingCollector {
    fn new(invocation_id: &str) -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            invocation_id: invocation_id.to_string(),
            events: Mutex::new(Vec::new()),
            spans: Mutex::new(HashMap::new()),
        })
    }

    fn events(&self) -> Vec<CapturedTiming> {
        self.events.lock().unwrap().clone()
    }
}

impl Subscriber for TimingCollector {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == TIMING_TARGET || metadata.is_span()
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.spans
            .lock()
            .unwrap()
            .insert(id, span.metadata().name().to_string());
        Id::from_u64(id)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}
    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if event.metadata().target() != TIMING_TARGET {
            return;
        }
        let mut captured = CapturedTiming::default();
        event.record(&mut captured);
        if captured.invocation_id.as_deref() == Some(self.invocation_id.as_str()) {
            self.events.lock().unwrap().push(captured);
        }
    }

    fn enter(&self, _span: &Id) {}
    fn exit(&self, _span: &Id) {}
}

struct WithDispatch<F> {
    future: F,
    dispatch: Dispatch,
}

impl<F: Future + Unpin> Future for WithDispatch<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let dispatch = self.dispatch.clone();
        tracing::dispatcher::with_default(&dispatch, || Pin::new(&mut self.future).poll(cx))
    }
}

fn run_with_collector(agent: &Agent, collector: Arc<TimingCollector>) -> Vec<AgentEvent> {
    let dispatch = Dispatch::new(CollectorWrapper(collector));
    let (mut run, _steer) = agent.start(vec![], "hi", CancellationToken::new()).unwrap();
    let collect_fut = Box::pin(async move {
        let mut events = Vec::new();
        while let Some(event) = run.next().await {
            events.push(event);
        }
        events
    });
    block_on(WithDispatch {
        future: collect_fut,
        dispatch,
    })
}

struct CollectorWrapper(Arc<TimingCollector>);

impl Subscriber for CollectorWrapper {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.0.enabled(metadata)
    }
    fn new_span(&self, span: &Attributes<'_>) -> Id {
        self.0.new_span(span)
    }
    fn record(&self, span: &Id, values: &Record<'_>) {
        self.0.record(span, values);
    }
    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.0.record_follows_from(span, follows);
    }
    fn event(&self, event: &Event<'_>) {
        self.0.event(event);
    }
    fn enter(&self, span: &Id) {
        self.0.enter(span);
    }
    fn exit(&self, span: &Id) {
        self.0.exit(span);
    }
}

fn invocation_ctx(session_id: &str, invocation_id: &str) -> InvocationContext {
    let identity = InvocationIdentity::root(
        session_id,
        "test-host",
        invocation_id,
        loom_core::ExecutionTrigger::UserInput,
    );
    InvocationContext::new(
        identity,
        ExecutionControl::new(CancellationToken::new()),
        Arc::new(NoopExecutionServices),
        Arc::new(NoopStateAccessor),
        "hi".into(),
    )
}

struct DelayedMultiStepProvider {
    calls: Mutex<usize>,
}

impl DelayedMultiStepProvider {
    fn new() -> Self {
        Self {
            calls: Mutex::new(0),
        }
    }
}

impl ModelProvider for DelayedMultiStepProvider {
    fn name(&self) -> &str {
        "delayed-multi-step"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        let idx = {
            let mut guard = self.calls.lock().unwrap();
            let current = *guard;
            *guard += 1;
            current
        };
        Box::pin(async_stream::stream! {
            if idx == 0 {
                futures_timer::Delay::new(Duration::from_millis(8)).await;
                yield ModelEvent::TextDelta {
                    index: 0,
                    delta: "calling".into(),
                };
                futures_timer::Delay::new(Duration::from_millis(8)).await;
                yield ModelEvent::Message(Message::assistant(vec![
                    ContentBlock::text("calling"),
                    ContentBlock::ToolCall {
                        id: "tc-1".into(),
                        name: "slow_echo".into(),
                        arguments: json!({"msg": "ping"}),
                        arguments_error: None,
                    },
                ]));
            } else {
                futures_timer::Delay::new(Duration::from_millis(8)).await;
                yield ModelEvent::TextDelta {
                    index: 0,
                    delta: "done".into(),
                };
                futures_timer::Delay::new(Duration::from_millis(8)).await;
                yield ModelEvent::Message(Message::assistant_text("done"));
            }
        })
    }
}

struct DelayedErrorProvider {
    emit_delta_first: bool,
}

impl ModelProvider for DelayedErrorProvider {
    fn name(&self) -> &str {
        "delayed-error"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        let emit_delta_first = self.emit_delta_first;
        Box::pin(async_stream::stream! {
            futures_timer::Delay::new(Duration::from_millis(6)).await;
            if emit_delta_first {
                yield ModelEvent::TextDelta {
                    index: 0,
                    delta: "partial".into(),
                };
                futures_timer::Delay::new(Duration::from_millis(6)).await;
            }
            yield ModelEvent::Error(LoomError::provider("boom"));
        })
    }
}

struct SlowPreflightHook;

#[async_trait]
impl Hook for SlowPreflightHook {
    async fn before_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        futures_timer::Delay::new(Duration::from_millis(12)).await;
        Ok(ToolGate::Allow)
    }
}

struct SlowEchoTool;

#[async_trait]
impl Tool for SlowEchoTool {
    fn name(&self) -> &str {
        "slow_echo"
    }

    fn description(&self) -> &str {
        "echoes after a short delay"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "msg": { "type": "string" } },
            "required": ["msg"]
        })
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        futures_timer::Delay::new(Duration::from_millis(12)).await;
        ToolResult::text(args["msg"].as_str().unwrap_or_default().to_string())
    }
}

#[test]
fn multi_step_turn_emits_monotonic_timing_and_tool_durations() {
    let inv_id = "inv-timing-multistep";
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(SlowPreflightHook));
    let agent = Agent::builder(Arc::new(DelayedMultiStepProvider::new()), "m")
        .tool(Arc::new(SlowEchoTool))
        .hooks(hooks)
        .invocation_context(invocation_ctx("sess-timing", inv_id))
        .build();

    let collector = TimingCollector::new(inv_id);
    let events = run_with_collector(&agent, Arc::clone(&collector));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    ));

    let captured = collector.events();
    assert_eq!(captured.len(), 2, "expected one timing event per turn");

    let t1 = &captured[0];
    assert_eq!(t1.turn, Some(1));
    assert_eq!(t1.session_id.as_deref(), Some("sess-timing"));
    let ttft1 = t1.ttft_ms.expect("turn 1 should record ttft_ms");
    let stream1 = t1.stream_ms.expect("turn 1 should record stream_ms");
    let preflight1 = t1.preflight_ms.expect("turn 1 should record preflight_ms");
    let exec1 = t1.tool_exec_ms.expect("turn 1 should record tool_exec_ms");
    assert!(ttft1 <= stream1, "ttft {ttft1} > stream {stream1}");
    assert!(
        preflight1 >= 5,
        "expected non-trivial preflight_ms, got {preflight1}"
    );
    assert!(exec1 >= 5, "expected non-trivial tool_exec_ms, got {exec1}");
    assert_eq!(t1.session_io_ms, Some(0));

    let t2 = &captured[1];
    assert_eq!(t2.turn, Some(2));
    let ttft2 = t2.ttft_ms.expect("turn 2 should record ttft_ms");
    let stream2 = t2.stream_ms.expect("turn 2 should record stream_ms");
    assert!(ttft2 <= stream2, "ttft {ttft2} > stream {stream2}");
    assert_eq!(t2.preflight_ms, Some(0));
    assert_eq!(t2.tool_exec_ms, Some(0));
}

#[test]
fn turn_without_tool_calls_records_stream_and_zero_tool_durations() {
    let inv_id = "inv-timing-single";
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("hello"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .invocation_context(invocation_ctx("sess-timing", inv_id))
        .build();

    let collector = TimingCollector::new(inv_id);
    let events = run_with_collector(&agent, Arc::clone(&collector));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    ));

    let captured = collector.events();
    assert_eq!(captured.len(), 1);
    let t1 = &captured[0];
    assert_eq!(t1.turn, Some(1));
    let ttft = t1.ttft_ms.expect("terminal message should record ttft_ms");
    let stream = t1.stream_ms.expect("stream_ms should be recorded");
    assert!(ttft <= stream);
    assert_eq!(t1.preflight_ms, Some(0));
    assert_eq!(t1.tool_exec_ms, Some(0));
}

#[test]
fn error_before_first_token_omits_ttft_field() {
    let inv_id = "inv-timing-err-before-ttft";
    let agent = Agent::builder(
        Arc::new(DelayedErrorProvider {
            emit_delta_first: false,
        }),
        "m",
    )
    .invocation_context(invocation_ctx("sess-timing", inv_id))
    .build();

    let collector = TimingCollector::new(inv_id);
    let events = run_with_collector(&agent, Arc::clone(&collector));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    ));

    let captured = collector.events();
    assert_eq!(captured.len(), 1);
    let t1 = &captured[0];
    assert_eq!(t1.turn, Some(1));
    assert_eq!(
        t1.ttft_ms, None,
        "ttft_ms must be absent before first token"
    );
    assert!(t1.stream_ms.is_some());
    assert_eq!(t1.preflight_ms, Some(0));
    assert_eq!(t1.tool_exec_ms, Some(0));
}

#[test]
fn delta_then_error_preserves_ttft_bounded_by_stream_ms() {
    let inv_id = "inv-timing-err-after-ttft";
    let agent = Agent::builder(
        Arc::new(DelayedErrorProvider {
            emit_delta_first: true,
        }),
        "m",
    )
    .invocation_context(invocation_ctx("sess-timing", inv_id))
    .build();

    let collector = TimingCollector::new(inv_id);
    let events = run_with_collector(&agent, Arc::clone(&collector));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    ));

    let captured = collector.events();
    assert_eq!(captured.len(), 1);
    let ttft = captured[0].ttft_ms.expect("delta should have set ttft_ms");
    let stream = captured[0].stream_ms.expect("stream_ms should be recorded");
    assert!(ttft <= stream, "ttft {ttft} > stream {stream}");
}
