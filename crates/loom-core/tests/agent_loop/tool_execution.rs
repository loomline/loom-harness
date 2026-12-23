use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::event::{AgentEndReason, AgentEvent, MessageDelta, ModelEvent};
use loom_core::message::{ContentBlock, Message, Role, ToolResult};
use loom_core::tool::{ExecutionMode, Tool, ToolContext};
use loom_testing::ScriptedProvider;

use crate::helpers::{EchoTool, blocks_text, message_text, result_text, run_all, tags};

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
