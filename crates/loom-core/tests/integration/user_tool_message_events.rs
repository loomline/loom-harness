use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
    Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echoes"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

fn describe(event: &AgentEvent) -> String {
    match event {
        AgentEvent::AgentStart => "agent_start".into(),
        AgentEvent::TurnStart { turn } => format!("turn_start:{turn}"),
        AgentEvent::MessageStart { message } => {
            format!("message_start:{:?}", message.role)
        }
        AgentEvent::MessageUpdate { .. } => "message_update".into(),
        AgentEvent::MessageEnd { message } => format!("message_end:{:?}", message.role),
        AgentEvent::ToolExecutionStart { tool_name, .. } => format!("tool_start:{tool_name}"),
        AgentEvent::ToolExecutionUpdate { .. } => "tool_update".into(),
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error,
            ..
        } => format!("tool_end:{tool_name}:{is_error}"),
        AgentEvent::TurnEnd { turn } => format!("turn_end:{turn}"),
        AgentEvent::AgentEnd { reason } => format!(
            "agent_end:{}",
            match reason {
                AgentEndReason::Completed => "completed",
                AgentEndReason::Cancelled => "cancelled",
                AgentEndReason::Error => "error",
                AgentEndReason::MaxTurns => "max_turns",
                AgentEndReason::Suspended => "suspended",
            }
        ),
        other => format!("{other:?}"),
    }
}

fn text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn user_and_tool_messages_emit_start_and_end_events() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "echo", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(EchoTool))
        .build();
    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "go", cancel).unwrap().0.collect());

    assert_eq!(
        events.iter().map(describe).collect::<Vec<_>>(),
        vec![
            "agent_start",
            "turn_start:1",
            "message_start:User",
            "message_end:User",
            "message_start:Assistant",
            "message_end:Assistant",
            "tool_start:echo",
            "tool_end:echo:false",
            "message_start:Tool",
            "message_end:Tool",
            "turn_end:1",
            "turn_start:2",
            "message_start:Assistant",
            "message_end:Assistant",
            "turn_end:2",
            "agent_end:completed",
        ]
    );

    match &events[3] {
        AgentEvent::MessageEnd { message } => {
            assert_eq!(message.role, Role::User);
            assert_eq!(text(&message.content), "go");
        }
        other => panic!("expected user message_end, got {other:?}"),
    }
    match &events[9] {
        AgentEvent::MessageEnd { message } => {
            assert_eq!(message.role, Role::Tool);
            assert_eq!(message.content.len(), 1);
            match &message.content[0] {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } => {
                    assert_eq!(tool_call_id, "c1");
                    assert!(!*is_error);
                    assert_eq!(text(content), "ok");
                }
                other => panic!("expected tool result block, got {other:?}"),
            }
        }
        other => panic!("expected tool message_end, got {other:?}"),
    }
}

#[test]
fn steered_user_message_events_are_emitted_on_the_next_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let agent = Agent::builder(provider, "m").build();
    let cancel = CancellationToken::new();
    let (mut run, steer) = agent.start(vec![], "start", cancel).unwrap();

    let mut events = Vec::new();
    loop {
        let event = block_on(run.next()).expect("event before first assistant end");
        let is_assistant_end = matches!(
            &event,
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant
        );
        events.push(event);
        if is_assistant_end {
            assert!(steer.steer("steered input"));
            break;
        }
    }
    events.extend(block_on(run.collect::<Vec<_>>()));

    let turn_two = events
        .iter()
        .position(|event| matches!(event, AgentEvent::TurnStart { turn: 2 }))
        .expect("turn 2");
    assert!(
        matches!(
            &events[turn_two + 1],
            AgentEvent::MessageStart { message } if message.role == Role::User
        ),
        "expected steered user message_start after turn_start:2, got {:?}",
        events.iter().map(describe).collect::<Vec<_>>()
    );
    match &events[turn_two + 2] {
        AgentEvent::MessageEnd { message } => {
            assert_eq!(message.role, Role::User);
            assert_eq!(text(&message.content), "steered input");
        }
        other => panic!("expected steered user message_end, got {other:?}"),
    }
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}
