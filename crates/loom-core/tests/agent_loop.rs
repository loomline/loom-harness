use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::LoomError;
use loom_core::event::{AgentEndReason, AgentEvent, MessageDelta, ModelEvent};
use loom_core::hooks::{ContextTransform, Hook, HookDecision, ToolCallContext};
use loom_core::message::{AgentInput, ContentBlock, Message, Role, StopReason, ToolResult};
use loom_core::provider::{ModelProvider, ModelRequest, ModelStream};
use loom_core::tool::{ExecutionMode, Tool, ToolContext};
use loom_testing::ScriptedProvider;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn tag(event: &AgentEvent) -> String {
    match event {
        AgentEvent::AgentStart => "agent_start".to_string(),
        AgentEvent::TurnStart { turn } => format!("turn_start:{turn}"),
        AgentEvent::MessageStart { .. } => "message_start".to_string(),
        AgentEvent::MessageUpdate { .. } => "message_update".to_string(),
        AgentEvent::MessageEnd { .. } => "message_end".to_string(),
        AgentEvent::ToolExecutionStart { tool_name, .. } => format!("tool_start:{tool_name}"),
        AgentEvent::ToolExecutionUpdate { .. } => "tool_update".to_string(),
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error,
            ..
        } => format!("tool_end:{tool_name}:{is_error}"),
        AgentEvent::RetryStart { .. } => "retry_start".to_string(),
        AgentEvent::RetryEnd { .. } => "retry_end".to_string(),
        AgentEvent::CompactionStart { .. } => "compaction_start".to_string(),
        AgentEvent::CompactionEnd { .. } => "compaction_end".to_string(),
        AgentEvent::TurnEnd { turn } => format!("turn_end:{turn}"),
        AgentEvent::AgentEnd { reason } => format!(
            "agent_end:{}",
            match reason {
                AgentEndReason::Completed => "completed",
                AgentEndReason::Cancelled => "cancelled",
                AgentEndReason::Error => "error",
                AgentEndReason::MaxTurns => "max_turns",
            }
        ),
        AgentEvent::Error { .. } => "error".to_string(),
        AgentEvent::Custom(_) => "custom".to_string(),
    }
}

fn tags(events: &[AgentEvent]) -> Vec<String> {
    events.iter().map(tag).collect()
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn message_text(message: &Message) -> String {
    blocks_text(&message.content)
}

fn result_text(result: &ToolResult) -> String {
    blocks_text(&result.content)
}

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

struct EchoTool {
    name: &'static str,
    received: Arc<Mutex<Vec<Value>>>,
}

impl EchoTool {
    fn new(name: &'static str, received: Arc<Mutex<Vec<Value>>>) -> Self {
        Self { name, received }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "echoes arguments"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.received.lock().unwrap().push(args.clone());
        ToolResult::text(format!("echo {}:{}", ctx.call_id, args))
    }
}

// ---------------------------------------------------------------------------
// 1. Multi-turn agentic loop + system context
// ---------------------------------------------------------------------------

#[test]
fn multi_turn_loop_with_tool_call_preserves_system_context() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "checking".into(),
            },
            ModelEvent::BlockEnd { index: 0 },
            ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("checking"),
                ContentBlock::tool_call("call-1", "echo", json!({"value": 42})),
            ])),
        ],
        vec![ModelEvent::Message(Message::assistant_text("All done"))],
    ]));
    let received = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(EchoTool::new("echo", received.clone())))
        .build();

    let events = run_all(&agent, vec![Message::system("you are a test")], "hello");

    assert_eq!(
        tags(&events),
        vec![
            "agent_start",
            "turn_start:1",
            "message_start",
            "message_end",
            "message_start",
            "message_update",
            "message_update",
            "message_end",
            "tool_start:echo",
            "tool_end:echo:false",
            "message_start",
            "message_end",
            "turn_end:1",
            "turn_start:2",
            "message_start",
            "message_end",
            "turn_end:2",
            "agent_end:completed",
        ]
    );

    assert_eq!(received.lock().unwrap().as_slice(), &[json!({"value": 42})]);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, "test-model");

    // Request 1: system message preserved verbatim, then the user input.
    assert_eq!(requests[0].messages.len(), 2);
    assert_eq!(requests[0].messages[0], Message::system("you are a test"));
    assert_eq!(requests[0].messages[1].role, Role::User);
    assert_eq!(message_text(&requests[0].messages[1]), "hello");

    // Request 2: [system, user, assistant(tool call), tool(results)].
    let second = &requests[1].messages;
    assert_eq!(second.len(), 4);
    assert_eq!(second[0], Message::system("you are a test"));
    assert_eq!(second[1].role, Role::User);
    assert_eq!(second[2].role, Role::Assistant);
    match &second[2].content[1] {
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            assert_eq!(id, "call-1");
            assert_eq!(name, "echo");
            assert_eq!(arguments, &json!({"value": 42}));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
    assert_eq!(second[3].role, Role::Tool);
    assert_eq!(second[3].content.len(), 1);
    match &second[3].content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "call-1");
            assert_eq!(tool_name.as_deref(), Some("echo"));
            assert!(!is_error);
            assert_eq!(
                blocks_text(content),
                format!("echo call-1:{}", json!({"value": 42}))
            );
        }
        other => panic!("expected tool result, got {other:?}"),
    }

    // MessageUpdate deltas mirrored the streamed ModelEvents.
    let updates: Vec<&MessageDelta> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageUpdate { delta } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        vec![
            &MessageDelta::TextDelta {
                index: 0,
                delta: "checking".into()
            },
            &MessageDelta::BlockEnd { index: 0 },
        ]
    );

    // ToolExecutionStart carries the original model arguments.
    let start = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                arguments,
            } => Some((tool_call_id, tool_name, arguments)),
            _ => None,
        })
        .expect("tool start event");
    assert_eq!(start.0, "call-1");
    assert_eq!(start.1, "echo");
    assert_eq!(start.2, &json!({"value": 42}));
}

// ---------------------------------------------------------------------------
// 2. Parallel batch
// ---------------------------------------------------------------------------

struct ConcurrencyState {
    active: AtomicUsize,
    max: AtomicUsize,
    order: Mutex<Vec<String>>,
}

impl ConcurrencyState {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            max: AtomicUsize::new(0),
            order: Mutex::new(Vec::new()),
        }
    }
}

struct DelayedTool {
    name: &'static str,
    delay_ms: u64,
    mode: ExecutionMode,
    state: Arc<ConcurrencyState>,
}

#[async_trait]
impl Tool for DelayedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "delayed tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let current = self.state.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.state.max.fetch_max(current, Ordering::SeqCst);
        futures_timer::Delay::new(Duration::from_millis(self.delay_ms)).await;
        self.state.active.fetch_sub(1, Ordering::SeqCst);
        self.state.order.lock().unwrap().push(self.name.to_string());
        ToolResult::text(format!("{}:{}", self.name, args["k"]))
    }
}

#[test]
fn parallel_batch_runs_concurrently_and_records_results_in_source_order() {
    let state = Arc::new(ConcurrencyState::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("id-a", "slow_a", json!({"k": 1})),
            ContentBlock::tool_call("id-b", "fast_b", json!({"k": 2})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(DelayedTool {
            name: "slow_a",
            delay_ms: 50,
            mode: ExecutionMode::Parallel,
            state: state.clone(),
        }))
        .tool(Arc::new(DelayedTool {
            name: "fast_b",
            delay_ms: 10,
            mode: ExecutionMode::Parallel,
            state: state.clone(),
        }))
        .build();

    let events = run_all(&agent, vec![], "go");

    assert_eq!(state.max.load(Ordering::SeqCst), 2);
    assert_eq!(*state.order.lock().unwrap(), vec!["fast_b", "slow_a"]);

    // Both starts precede any end; ends follow completion order while the
    // final tool-result blocks stay in source order.
    assert_eq!(
        tags(&events),
        vec![
            "agent_start",
            "turn_start:1",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "tool_start:slow_a",
            "tool_start:fast_b",
            "tool_end:fast_b:false",
            "tool_end:slow_a:false",
            "message_start",
            "message_end",
            "turn_end:1",
            "turn_start:2",
            "message_start",
            "message_end",
            "turn_end:2",
            "agent_end:completed",
        ]
    );

    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    assert_eq!(tool_msg.content.len(), 2);
    let ids: Vec<String> = tool_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec!["id-a", "id-b"]);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult { content, .. } => {
            assert_eq!(blocks_text(content), "slow_a:1");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    match &tool_msg.content[1] {
        ContentBlock::ToolResult { content, .. } => {
            assert_eq!(blocks_text(content), "fast_b:2");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 3. Sequential batch
// ---------------------------------------------------------------------------

#[test]
fn batch_with_a_sequential_tool_runs_entirely_sequentially() {
    let state = Arc::new(ConcurrencyState::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("id-1", "seq_a", json!({"k": 1})),
            ContentBlock::tool_call("id-2", "par_b", json!({"k": 2})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(DelayedTool {
            name: "seq_a",
            delay_ms: 30,
            mode: ExecutionMode::Sequential,
            state: state.clone(),
        }))
        .tool(Arc::new(DelayedTool {
            name: "par_b",
            delay_ms: 30,
            mode: ExecutionMode::Parallel,
            state: state.clone(),
        }))
        .build();

    let events = run_all(&agent, vec![], "go");

    assert_eq!(state.max.load(Ordering::SeqCst), 1);
    assert_eq!(*state.order.lock().unwrap(), vec!["seq_a", "par_b"]);

    let tool_events: Vec<String> = tags(&events)
        .into_iter()
        .filter(|t| t.starts_with("tool_"))
        .collect();
    assert_eq!(
        tool_events,
        vec![
            "tool_start:seq_a",
            "tool_start:par_b",
            "tool_end:seq_a:false",
            "tool_end:par_b:false",
        ]
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

// ---------------------------------------------------------------------------
// 4. Per-tool timeout
// ---------------------------------------------------------------------------

struct HangingTool {
    timeout: Option<Duration>,
}

#[async_trait]
impl Tool for HangingTool {
    fn name(&self) -> &str {
        "slow"
    }

    fn description(&self) -> &str {
        "hangs for a long time"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        futures_timer::Delay::new(Duration::from_secs(10)).await;
        ToolResult::text("too late")
    }
}

#[test]
fn tool_timeout_returns_error_result_and_loop_continues() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "slow", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let timeout = Duration::from_millis(30);
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(HangingTool {
            timeout: Some(timeout),
        }))
        .build();

    let events = run_all(&agent, vec![], "go");

    let expected = format!("tool timed out after {}s", timeout.as_secs_f64());
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("tool end event");
    assert!(end.is_error);
    assert_eq!(result_text(end), expected);

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert!(tags(&events).contains(&"turn_start:2".to_string()));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(is_error);
            assert_eq!(blocks_text(content), expected);
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 5. Cancellation during model streaming
// ---------------------------------------------------------------------------

struct PendingProvider;

impl ModelProvider for PendingProvider {
    fn name(&self) -> &str {
        "pending"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        futures::stream::once(async {
            ModelEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            }
        })
        .chain(futures::stream::pending())
        .boxed()
    }
}

#[test]
fn cancellation_during_model_stream_ends_cancelled() {
    let agent = Agent::builder(Arc::new(PendingProvider), "m").build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "hi", cancel.clone()).unwrap();

    assert_eq!(block_on(run.next()), Some(AgentEvent::AgentStart));
    assert_eq!(
        block_on(run.next()),
        Some(AgentEvent::TurnStart { turn: 1 })
    );
    loop {
        match block_on(run.next()) {
            Some(AgentEvent::MessageUpdate {
                delta: MessageDelta::TextDelta { delta, .. },
            }) => {
                assert_eq!(delta, "partial");
                break;
            }
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before delta"),
            Some(_) => {}
            None => panic!("run ended before delta"),
        }
    }

    cancel.cancel();
    let rest: Vec<AgentEvent> = block_on(run.collect());
    assert_eq!(
        rest,
        vec![
            AgentEvent::MessageEnd {
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::text("partial")],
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
    assert!(!rest.iter().any(|event| matches!(
        event,
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    )));
}

// ---------------------------------------------------------------------------
// 6. Cancellation during a tool
// ---------------------------------------------------------------------------

struct PendingTool;

#[async_trait]
impl Tool for PendingTool {
    fn name(&self) -> &str {
        "pending_tool"
    }

    fn description(&self) -> &str {
        "waits forever"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

#[test]
fn cancellation_during_tool_execution_ends_cancelled() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "pending_tool", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("never"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(PendingTool))
        .build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "hi", cancel.clone()).unwrap();

    loop {
        match block_on(run.next()) {
            Some(AgentEvent::ToolExecutionStart { .. }) => {
                cancel.cancel();
                break;
            }
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before tool started"),
            Some(_) => {}
            None => panic!("run ended prematurely"),
        }
    }

    let rest: Vec<AgentEvent> = block_on(run.collect());
    let end = rest
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } => Some((tool_call_id.clone(), result.clone(), *is_error)),
            _ => None,
        })
        .expect("started tool must be closed on cancellation");
    assert_eq!(end.0, "c1");
    assert!(end.2);
    assert_eq!(end.1.error_kind_of(), Some(loom_core::ErrorKind::Cancelled));
    assert!(rest.iter().any(
        |event| matches!(event, AgentEvent::MessageEnd { message } if message.role == Role::Tool)
    ));
    assert!(rest.contains(&AgentEvent::TurnEnd { turn: 1 }));
    assert_eq!(
        rest.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert_eq!(provider.requests().len(), 1);
}

// ---------------------------------------------------------------------------
// 7. Steering injection
// ---------------------------------------------------------------------------

#[test]
fn steering_injects_user_message_between_turns() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m").build();
    let cancel = CancellationToken::new();
    let (mut run, steer) = agent.start(vec![], "start", cancel).unwrap();

    let mut events = Vec::new();
    loop {
        let event = block_on(run.next()).expect("event before first message end");
        let is_end = matches!(event, AgentEvent::MessageEnd { .. });
        events.push(event);
        if is_end {
            assert!(steer.steer("steered input"));
            break;
        }
    }
    events.extend(block_on(run.collect::<Vec<_>>()));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].messages;
    assert_eq!(second.len(), 3);
    let last = second.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(message_text(last), "steered input");

    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnStart { turn: 2 }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolExecutionStart { .. }))
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

// ---------------------------------------------------------------------------
// 8. Unknown tool call
// ---------------------------------------------------------------------------

#[test]
fn unknown_tool_returns_error_result_and_loop_continues() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "missing", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m").build();

    let events = run_all(&agent, vec![], "go");

    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error,
                ..
            } => Some((tool_name, result, is_error)),
            _ => None,
        })
        .expect("tool end event");
    assert_eq!(end.0, "missing");
    assert!(*end.2);
    assert!(end.1.is_error);
    assert_eq!(result_text(end.1), "unknown tool: missing");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            assert!(is_error);
            assert_eq!(blocks_text(content), "unknown tool: missing");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 9. Hooks
// ---------------------------------------------------------------------------

struct RecordingHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingHook {
    async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("transform_input:{}", input_text(input)));
        if let Some(ContentBlock::Text { text }) = input.content.first_mut() {
            text.push_str("-ti");
        }
        Ok(())
    }

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("transform_context".into());
        for message in context.messages.iter_mut() {
            if message.role == Role::User {
                for block in &mut message.content {
                    if let ContentBlock::Text { text } = block
                        && !text.ends_with("-ctx")
                    {
                        text.push_str("-ctx");
                    }
                }
                break;
            }
        }
        Ok(())
    }

    async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before_provider_request:{}", request.model));
        request.params.temperature = Some(0.5);
        Ok(HookDecision::Continue)
    }

    async fn after_provider_response(&self, message: &mut Message) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push("after_provider_response".into());
        if let Some(ContentBlock::Text { text }) = message.content.first_mut() {
            text.push_str("-hook");
        }
        Ok(())
    }

    async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before_tool_call:{}", call.tool_name));
        if call.tool_name == "denied" {
            return Ok(HookDecision::Deny("policy".into()));
        }
        if call.tool_name == "echo" {
            call.arguments = json!({"value": 99});
        }
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("after_tool_call:{}", call.tool_name));
        if call.tool_name == "echo" {
            result.content = vec![ContentBlock::text("rewritten-result")];
        }
        Ok(())
    }
}

#[test]
fn hooks_are_invoked_and_can_mutate_lifecycle_data() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let echo_received = Arc::new(Mutex::new(Vec::new()));
    let denied_received = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("working"),
            ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
            ContentBlock::tool_call("c2", "denied", json!({"value": 2})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("final"))],
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(EchoTool::new("echo", echo_received.clone())))
        .tool(Arc::new(EchoTool::new("denied", denied_received.clone())))
        .hook(Arc::new(RecordingHook { log: log.clone() }))
        .build();

    let events = run_all(&agent, vec![], "hi");

    // transform_input modified the user message.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(message_text(&requests[0].messages[0]), "hi-ti-ctx");

    // before_provider_request saw the request and changed params.
    assert_eq!(requests[0].params.temperature, Some(0.5));
    assert_eq!(requests[1].params.temperature, Some(0.5));

    // before_tool_call rewrote echo's args; tool saw the rewritten args.
    assert_eq!(
        echo_received.lock().unwrap().as_slice(),
        &[json!({"value": 99})]
    );
    // Start event still carries the original model arguments.
    let start = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                arguments,
                ..
            } if tool_call_id == "c1" => Some(arguments.clone()),
            _ => None,
        })
        .expect("start for c1");
    assert_eq!(start, json!({"value": 1}));

    // Denied tool never executed.
    assert!(denied_received.lock().unwrap().is_empty());
    let denied_end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } if tool_call_id == "c2" => Some((result.clone(), *is_error)),
            _ => None,
        })
        .expect("end for c2");
    assert!(denied_end.1);
    assert!(denied_end.0.is_error);
    assert!(result_text(&denied_end.0).contains("denied"));
    assert_eq!(result_text(&denied_end.0), "tool call denied: policy");

    // after_tool_call rewrote echo's result.
    let echo_end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } if tool_call_id == "c1" => Some((result.clone(), *is_error)),
            _ => None,
        })
        .expect("end for c1");
    assert!(!echo_end.1);
    assert_eq!(result_text(&echo_end.0), "rewritten-result");

    // after_provider_response mutated the assistant message before MessageEnd.
    let message_ends: Vec<&Message> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(message_ends.len(), 2);
    assert_eq!(message_text(message_ends[0]), "working-hook");
    assert_eq!(message_text(message_ends[1]), "final-hook");

    // Provider's second request carries the mutated assistant message and the
    // hook-rewritten / denied tool results.
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    assert_eq!(tool_msg.content.len(), 2);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(!is_error);
            assert_eq!(blocks_text(content), "rewritten-result");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    match &tool_msg.content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c2");
            assert!(*is_error);
            assert_eq!(blocks_text(content), "tool call denied: policy");
        }
        other => panic!("expected tool result, got {other:?}"),
    }

    // Every hook method was invoked.
    let log = log.lock().unwrap().clone();
    for expected in [
        "transform_input:hi",
        "transform_context",
        "before_provider_request:test-model",
        "after_provider_response",
        "before_tool_call:echo",
        "before_tool_call:denied",
        "after_tool_call:echo",
    ] {
        assert!(
            log.iter().any(|entry| entry == expected),
            "missing hook call {expected} in {log:?}"
        );
    }
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

struct FailingInputHook;

#[async_trait]
impl Hook for FailingInputHook {
    async fn transform_input(&self, _input: &mut AgentInput) -> Result<(), LoomError> {
        Err(LoomError::config("bad input"))
    }
}

fn input_text(input: &AgentInput) -> String {
    input
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn transform_input_hook_error_ends_run_with_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingInputHook))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        tags(&events),
        vec!["agent_start", "error", "agent_end:error"]
    );
    assert_eq!(
        events[1],
        AgentEvent::Error {
            error: LoomError::config("bad input")
        }
    );
    assert_eq!(
        events[2],
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    );
    assert!(provider.requests().is_empty());
}

// ---------------------------------------------------------------------------
// 10. max_turns
// ---------------------------------------------------------------------------

#[test]
fn max_turns_ends_with_max_turns_reason_without_another_model_call() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("never"))],
    ]));
    let received = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(EchoTool::new("echo", received.clone())))
        .max_turns(1)
        .build();

    let events = run_all(&agent, vec![], "go");

    assert_eq!(
        tags(&events),
        vec![
            "agent_start",
            "turn_start:1",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "tool_start:echo",
            "tool_end:echo:false",
            "message_start",
            "message_end",
            "turn_end:1",
            "agent_end:max_turns",
        ]
    );
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnStart { turn: 2 }))
    );
}
