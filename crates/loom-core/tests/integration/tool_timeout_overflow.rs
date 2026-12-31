use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Tool,
    ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct MaxTimeoutTool;

#[async_trait]
impl Tool for MaxTimeoutTool {
    fn name(&self) -> &str {
        "max_timeout"
    }

    fn description(&self) -> &str {
        "returns immediately with an unrepresentable timeout"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::MAX)
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[test]
fn unrepresentable_tool_timeout_does_not_panic() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "max_timeout", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(MaxTimeoutTool))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let ended = events.iter().any(|event| {
        matches!(
            event,
            AgentEvent::ToolExecutionEnd {
                tool_name,
                is_error: false,
                ..
            } if tool_name == "max_timeout"
        )
    });
    assert!(ended, "tool execution should complete without a timeout");
}
