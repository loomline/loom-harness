use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEvent, CancellationToken, ContentBlock, Hook, HookEvent, LoomError, Message,
    ModelEvent, StopReason, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct NoopTool;

#[async_trait]
impl Tool for NoopTool {
    fn name(&self) -> &str {
        "calc"
    }

    fn description(&self) -> &str {
        "noop tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("should not run")
    }
}

#[derive(Default)]
struct ToolEventCounter {
    starts: AtomicUsize,
    ends: AtomicUsize,
}

#[async_trait]
impl Hook for ToolEventCounter {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        match event {
            HookEvent::ToolCallStart { .. } => {
                self.starts.fetch_add(1, Ordering::SeqCst);
            }
            HookEvent::ToolCallEnd { .. } => {
                self.ends.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn max_tokens_synthetic_calls_skip_tool_call_hook_notifications() {
    let mut truncated = Message::assistant(vec![ContentBlock::tool_call(
        "c1",
        "calc",
        json!({"count": "1"}),
    )]);
    truncated.stop_reason = Some(StopReason::MaxTokens);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(truncated)],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let counter = Arc::new(ToolEventCounter::default());
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(NoopTool))
        .hook(counter.clone())
        .build();

    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "go", cancel).unwrap().0.collect());

    assert_eq!(
        counter.starts.load(Ordering::SeqCst),
        0,
        "synthetic truncated calls must not emit ToolCallStart hook notifications"
    );
    assert_eq!(
        counter.ends.load(Ordering::SeqCst),
        0,
        "synthetic truncated calls must not emit ToolCallEnd hook notifications"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionStart { tool_call_id, .. } if tool_call_id == "c1"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } if tool_call_id == "c1"
    )));
}
