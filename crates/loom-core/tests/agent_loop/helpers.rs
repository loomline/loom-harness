use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::event::{AgentEndReason, AgentEvent};
use loom_core::message::{ContentBlock, Message, ToolResult};
use loom_core::tool::{Tool, ToolContext};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub(crate) fn tag(event: &AgentEvent) -> String {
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
        AgentEvent::BoundaryEntries { entries } => format!("boundary_entries:{}", entries.len()),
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
        AgentEvent::Error { .. } => "error".to_string(),
        AgentEvent::Custom(_) => "custom".to_string(),
    }
}

pub(crate) fn tags(events: &[AgentEvent]) -> Vec<String> {
    events.iter().map(tag).collect()
}

pub(crate) fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

pub(crate) fn message_text(message: &Message) -> String {
    blocks_text(&message.content)
}

pub(crate) fn result_text(result: &ToolResult) -> String {
    blocks_text(&result.content)
}

pub(crate) fn run_all(agent: &Agent, context: Vec<Message>, input: &str) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(context, input, cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

pub(crate) struct EchoTool {
    name: &'static str,
    received: Arc<Mutex<Vec<Value>>>,
}

impl EchoTool {
    pub(crate) fn new(name: &'static str, received: Arc<Mutex<Vec<Value>>>) -> Self {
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
