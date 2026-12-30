use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::channel::mpsc;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::ErrorKind;
use loom_core::event::{AgentEndReason, AgentEvent, ModelEvent};
use loom_core::hooks::{Hook, ToolCallPayload, ToolGate};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{ExecutionMode, Tool, ToolContext, ToolUpdateSender};
use loom_testing::ScriptedProvider;

struct StreamingTool {
    name: &'static str,
    mode: ExecutionMode,
    timeout: Option<Duration>,
    updates: usize,
    delay: Duration,
}

impl StreamingTool {
    fn new(name: &'static str, mode: ExecutionMode, updates: usize, delay: Duration) -> Self {
        Self {
            name,
            mode,
            timeout: None,
            updates,
            delay,
        }
    }
}

#[async_trait]
impl Tool for StreamingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "streams progress updates"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        for n in 0..self.updates {
            if !self.delay.is_zero() {
                futures_timer::Delay::new(self.delay).await;
            }
            ctx.emit_update(json!({"n": n}));
        }
        ToolResult::text(format!("done:{}", ctx.call_id))
    }
}

struct HangingStreamingTool;

#[async_trait]
impl Tool for HangingStreamingTool {
    fn name(&self) -> &str {
        "hang"
    }

    fn description(&self) -> &str {
        "emits one update then hangs"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_millis(20))
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        ctx.emit_update(json!({"note": "before hang"}));
        futures::future::pending::<()>().await;
        ToolResult::text("never")
    }
}

fn run_agent(
    tools: Vec<Arc<dyn Tool>>,
    tool_calls: Vec<ContentBlock>,
    hooks: Vec<Arc<dyn Hook>>,
) -> (Vec<AgentEvent>, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(tool_calls))],
        vec![ModelEvent::Message(Message::assistant_text("all done"))],
    ]));
    let mut builder = Agent::builder(provider.clone(), "m");
    for tool in tools {
        builder = builder.tool(tool);
    }
    for hook in hooks {
        builder = builder.hook(hook);
    }
    let agent = builder.build();
    let cancel = CancellationToken::new();
    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    (events, provider)
}

fn tool_events(events: &[AgentEvent]) -> Vec<&AgentEvent> {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::ToolExecutionStart { .. }
                    | AgentEvent::ToolExecutionUpdate { .. }
                    | AgentEvent::ToolExecutionEnd { .. }
            )
        })
        .collect()
}

#[test]
fn sequential_tool_updates_stream_before_end() {
    let (events, _provider) = run_agent(
        vec![Arc::new(StreamingTool::new(
            "stream",
            ExecutionMode::Sequential,
            3,
            Duration::ZERO,
        ))],
        vec![ContentBlock::tool_call("c1", "stream", json!({}))],
        vec![],
    );

    let tool = tool_events(&events);
    assert_eq!(tool.len(), 5);
    assert!(matches!(
        tool[0],
        AgentEvent::ToolExecutionStart { tool_call_id, tool_name, .. }
            if tool_call_id == "c1" && tool_name == "stream"
    ));
    for (i, expected) in [0, 1, 2].into_iter().enumerate() {
        match tool[i + 1] {
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                update,
            } => {
                assert_eq!(tool_call_id, "c1");
                assert_eq!(tool_name, "stream");
                assert_eq!(update, &json!({"n": expected}));
            }
            other => panic!("expected update, got {other:?}"),
        }
    }
    match tool[4] {
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            result,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(!is_error);
            assert_eq!(result.content, vec![ContentBlock::text("done:c1")]);
        }
        other => panic!("expected end, got {other:?}"),
    }
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

#[test]
fn sequential_batch_runs_whole_batch_in_source_order() {
    let (events, _provider) = run_agent(
        vec![
            Arc::new(StreamingTool::new(
                "a",
                ExecutionMode::Sequential,
                1,
                Duration::ZERO,
            )),
            Arc::new(StreamingTool::new(
                "b",
                ExecutionMode::Parallel,
                1,
                Duration::ZERO,
            )),
        ],
        vec![
            ContentBlock::tool_call("c1", "a", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ],
        vec![],
    );
    let labels: Vec<String> = tool_events(&events)
        .iter()
        .map(|event| match event {
            AgentEvent::ToolExecutionStart { tool_name, .. } => format!("start:{tool_name}"),
            AgentEvent::ToolExecutionUpdate { tool_call_id, .. } => {
                format!("update:{tool_call_id}")
            }
            AgentEvent::ToolExecutionEnd { tool_name, .. } => format!("end:{tool_name}"),
            other => panic!("unexpected tool event {other:?}"),
        })
        .collect();
    assert_eq!(
        labels,
        vec![
            "start:a",
            "start:b",
            "update:c1",
            "end:a",
            "update:c2",
            "end:b"
        ]
    );
}

#[test]
fn parallel_emits_starts_first_orders_updates_before_own_end_and_ends_by_completion() {
    let (events, _provider) = run_agent(
        vec![
            Arc::new(StreamingTool::new(
                "a",
                ExecutionMode::Parallel,
                2,
                Duration::from_millis(10),
            )),
            Arc::new(StreamingTool::new(
                "b",
                ExecutionMode::Parallel,
                1,
                Duration::ZERO,
            )),
        ],
        vec![
            ContentBlock::tool_call("c1", "a", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ],
        vec![],
    );

    let tool: Vec<&AgentEvent> = tool_events(&events);
    // First two tool events are the starts for every call in source order.
    assert!(matches!(
        tool[0],
        AgentEvent::ToolExecutionStart { tool_call_id, .. } if tool_call_id == "c1"
    ));
    assert!(matches!(
        tool[1],
        AgentEvent::ToolExecutionStart { tool_call_id, .. } if tool_call_id == "c2"
    ));

    let updates: Vec<&AgentEvent> = tool
        .iter()
        .filter(|event| matches!(event, AgentEvent::ToolExecutionUpdate { .. }))
        .copied()
        .collect();
    assert_eq!(updates.len(), 3);

    let a_updates: Vec<Value> = updates
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                update,
                ..
            } if tool_call_id == "c1" => Some(update.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(a_updates, vec![json!({"n": 0}), json!({"n": 1})]);
    assert!(updates.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionUpdate { tool_call_id, .. } if tool_call_id == "c2"
    )));

    // Each call's updates precede its own terminal end; another call's later
    // updates may interleave after an earlier completion.
    for event in &updates {
        let AgentEvent::ToolExecutionUpdate { tool_call_id, .. } = event else {
            unreachable!()
        };
        let update_pos = tool
            .iter()
            .position(|candidate| std::ptr::eq(*candidate, *event))
            .unwrap();
        let end_pos = tool
            .iter()
            .position(|candidate| {
                matches!(
                    candidate,
                    AgentEvent::ToolExecutionEnd { tool_call_id: end_id, .. }
                        if end_id == tool_call_id
                )
            })
            .unwrap();
        assert!(
            update_pos < end_pos,
            "update for {tool_call_id} emitted after its end"
        );
    }

    // Ends follow completion order: the zero-delay tool finishes before the
    // tool that delays between updates.
    let ends: Vec<(&str, &str)> = tool
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                ..
            } => Some((tool_call_id.as_str(), tool_name.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec![("c2", "b"), ("c1", "a")]);
}

#[test]
fn timeout_result_carries_tool_timeout_kind_and_drains_updates_first() {
    let (events, _provider) = run_agent(
        vec![Arc::new(HangingStreamingTool)],
        vec![ContentBlock::tool_call("c1", "hang", json!({}))],
        vec![],
    );

    let tool = tool_events(&events);
    let update_idx = tool
        .iter()
        .position(|event| matches!(event, AgentEvent::ToolExecutionUpdate { .. }))
        .expect("update emitted before hang");
    let end_idx = tool
        .iter()
        .position(|event| matches!(event, AgentEvent::ToolExecutionEnd { .. }))
        .expect("end emitted after timeout");
    assert!(update_idx < end_idx);

    match &tool[end_idx] {
        AgentEvent::ToolExecutionEnd {
            result, is_error, ..
        } => {
            assert!(is_error);
            assert!(result.is_error);
            let error = result.error.as_ref().expect("structured timeout error");
            assert_eq!(error.kind, ErrorKind::ToolTimeout);
            assert!(
                error.message.starts_with("tool timed out after "),
                "got {}",
                error.message
            );
        }
        other => panic!("expected end, got {other:?}"),
    }
    // The loop continues after a tool timeout and finishes on the next turn.
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

struct DenyHook;

#[async_trait]
impl Hook for DenyHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, loom_core::LoomError> {
        if call.tool_name == "denied" {
            return Ok(ToolGate::DenyToModel {
                reason: "nope".into(),
            });
        }
        Ok(ToolGate::Allow)
    }
}

#[test]
fn denied_and_unknown_calls_emit_no_updates_and_typed_error_kinds() {
    let (events, _provider) = run_agent(
        vec![Arc::new(StreamingTool::new(
            "denied",
            ExecutionMode::Sequential,
            1,
            Duration::ZERO,
        ))],
        vec![
            ContentBlock::tool_call("c1", "denied", json!({})),
            ContentBlock::tool_call("c2", "missing", json!({})),
        ],
        vec![Arc::new(DenyHook)],
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolExecutionUpdate { .. }))
    );
    let ends: Vec<&AgentEvent> = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::ToolExecutionEnd { .. }))
        .collect();
    assert_eq!(ends.len(), 2);
    match ends[0] {
        AgentEvent::ToolExecutionEnd { result, .. } => {
            assert_eq!(result.error_kind_of(), Some(ErrorKind::Permission));
            let error = result.error.as_ref().unwrap();
            assert!(error.message.starts_with("tool call denied: "));
        }
        other => panic!("expected end, got {other:?}"),
    }
    match ends[1] {
        AgentEvent::ToolExecutionEnd { result, .. } => {
            assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
            assert_eq!(
                result.content,
                vec![ContentBlock::text("unknown tool: missing")]
            );
        }
        other => panic!("expected end, got {other:?}"),
    }
}

#[test]
fn emit_update_returns_false_without_receiver() {
    let ctx = ToolContext {
        call_id: "c1".into(),
        tool_name: "t".into(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    };
    assert!(!ctx.emit_update(json!({"n": 0})));

    let (tx, rx) = mpsc::unbounded::<Value>();
    let sender = ToolUpdateSender::new(tx);
    let ctx = ToolContext {
        call_id: "c1".into(),
        tool_name: "t".into(),
        cancel: CancellationToken::new(),
        updates: Some(sender),
        nested_depth: 0,
        ..Default::default()
    };
    assert!(ctx.emit_update(json!({"n": 1})));
    drop(rx);
    assert!(!ctx.emit_update(json!({"n": 2})));
}
