use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::{AgentEndReason, AgentEvent, MessageDelta, ModelEvent};
use loom_core::message::{ContentBlock, Message, Role, StopReason, ToolResult};
use loom_core::provider::{ModelProvider, ModelRequest, ModelStream};
use loom_core::tool::{Tool, ToolContext};
use loom_testing::ScriptedProvider;

use crate::helpers::{EchoTool, message_text, run_all, tags};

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
