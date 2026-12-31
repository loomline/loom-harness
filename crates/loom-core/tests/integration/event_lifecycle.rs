use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message,
    ModelEvent, ModelProvider, ModelRequest, ModelStream, Role, StopReason, Tool, ToolContext,
    ToolResult,
};
use loom_testing::ScriptedProvider;

struct PendingDeltaProvider;

impl ModelProvider for PendingDeltaProvider {
    fn name(&self) -> &str {
        "pending-delta"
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

struct DeltaThenErrorProvider;

impl ModelProvider for DeltaThenErrorProvider {
    fn name(&self) -> &str {
        "delta-then-error"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        futures::stream::iter(vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            },
            ModelEvent::Error(LoomError::provider("stream boom")),
        ])
        .boxed()
    }
}

struct PendingTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for PendingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "waits forever"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

fn assistant_message(event: &AgentEvent) -> Option<&Message> {
    match event {
        AgentEvent::MessageEnd { message } if message.role == Role::Assistant => Some(message),
        _ => None,
    }
}

#[test]
fn cancel_during_stream_finalizes_partial_assistant_message() {
    let agent = Agent::builder(Arc::new(PendingDeltaProvider), "m").build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "hi", cancel.clone()).unwrap();

    loop {
        match block_on(run.next()) {
            Some(AgentEvent::MessageUpdate { .. }) => break,
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before delta"),
            Some(_) => {}
            None => panic!("run ended before delta"),
        }
    }
    cancel.cancel();
    let rest: Vec<AgentEvent> = block_on(run.collect());

    assert_eq!(
        rest.iter()
            .map(|event| match event {
                AgentEvent::MessageEnd { .. } => "message_end",
                AgentEvent::TurnEnd { .. } => "turn_end",
                AgentEvent::AgentEnd { .. } => "agent_end",
                _ => "other",
            })
            .collect::<Vec<_>>(),
        vec!["message_end", "turn_end", "agent_end"]
    );
    let partial = assistant_message(&rest[0]).expect("partial assistant message");
    assert_eq!(partial.stop_reason, Some(StopReason::Cancelled));
    assert_eq!(partial.content, vec![ContentBlock::text("partial")]);
    assert_eq!(rest[1], AgentEvent::TurnEnd { turn: 1 });
    assert_eq!(
        rest[2],
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }
    );
}

#[test]
fn error_mid_stream_finalizes_partial_assistant_message() {
    let agent = Agent::builder(Arc::new(DeltaThenErrorProvider), "m").build();
    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "hi", cancel).unwrap().0.collect());

    let error_index = events
        .iter()
        .position(|event| matches!(event, AgentEvent::Error { .. }))
        .expect("error event");
    let message_end_index = events
        .iter()
        .position(|event| matches!(event, AgentEvent::MessageEnd { message } if message.role == Role::Assistant))
        .expect("assistant message_end");
    let turn_end_index = events
        .iter()
        .position(|event| matches!(event, AgentEvent::TurnEnd { turn: 1 }))
        .expect("turn_end");
    assert!(error_index < message_end_index);
    assert!(message_end_index < turn_end_index);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );

    let partial = assistant_message(&events[message_end_index]).unwrap();
    assert_eq!(partial.stop_reason, Some(StopReason::Error));
    assert_eq!(partial.content, vec![ContentBlock::text("partial")]);
}

#[test]
fn cancel_during_tool_batch_closes_started_tools_and_records_results() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "pending_a", json!({})),
            ContentBlock::tool_call("c2", "pending_b", json!({})),
        ]),
    )]]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(PendingTool {
            name: "pending_a",
            calls: calls.clone(),
        }))
        .tool(Arc::new(PendingTool {
            name: "pending_b",
            calls: calls.clone(),
        }))
        .build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "go", cancel.clone()).unwrap();

    let mut starts = 0;
    loop {
        match block_on(run.next()) {
            Some(AgentEvent::ToolExecutionStart { .. }) => {
                starts += 1;
                if starts == 2 {
                    cancel.cancel();
                    break;
                }
            }
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before tools started"),
            Some(_) => {}
            None => panic!("run ended prematurely"),
        }
    }
    let rest: Vec<AgentEvent> = block_on(run.collect());

    let start_ids: Vec<String> = Vec::new();
    let ended_ids: Vec<String> = rest
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                is_error,
                ..
            } => {
                assert!(*is_error);
                Some(tool_call_id.clone())
            }
            _ => None,
        })
        .collect();
    assert!(start_ids.is_empty());
    assert_eq!(ended_ids, vec!["c1".to_string(), "c2".to_string()]);

    let tool_message = rest
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Tool => Some(message),
            _ => None,
        })
        .expect("tool result message");
    let ids: Vec<String> = tool_message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                assert!(*is_error);
                assert!(format!("{content:?}").contains("cancel"));
                Some(tool_call_id.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec!["c1", "c2"]);
    assert!(rest.contains(&AgentEvent::TurnEnd { turn: 1 }));
    assert_eq!(
        rest.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
}

#[test]
fn cancel_after_assistant_tool_calls_before_execution_still_records_results() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("c1", "pending_a", json!({}))]),
    )]]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(PendingTool {
            name: "pending_a",
            calls: calls.clone(),
        }))
        .build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "go", cancel.clone()).unwrap();
    loop {
        match block_on(run.next()) {
            Some(AgentEvent::MessageEnd { message }) if message.role == Role::Assistant => {
                cancel.cancel();
                break;
            }
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before assistant message"),
            Some(_) => {}
            None => panic!("run ended prematurely"),
        }
    }
    let rest: Vec<AgentEvent> = block_on(run.collect());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let tool_message = rest
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Tool => Some(message),
            _ => None,
        })
        .expect("tool result message with cancelled block");
    assert_eq!(tool_message.content.len(), 1);
    assert_eq!(
        rest.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
}
