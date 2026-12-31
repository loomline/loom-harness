use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, HookEvent, LoomError,
    Message, ModelEvent, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct CancelOnStartHook {
    cancel: CancellationToken,
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for CancelOnStartHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        match event {
            HookEvent::ToolCallStart { tool_call_id, .. } => {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("start:{tool_call_id}"));
                self.cancel.cancel();
            }
            HookEvent::ToolCallEnd { tool_call_id, .. } => {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("end:{tool_call_id}"));
            }
            _ => {}
        }
        Ok(())
    }
}

struct SlowTool;

#[async_trait]
impl Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }

    fn description(&self) -> &str {
        "never reached"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[test]
fn cancelled_started_call_emits_tool_call_end_hook() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("c1", "slow", json!({}))]),
    )]]));
    let cancel = CancellationToken::new();
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(SlowTool))
        .hook(Arc::new(CancelOnStartHook {
            cancel: cancel.clone(),
            events: hook_events.clone(),
        }))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert_eq!(
        *hook_events.lock().unwrap(),
        vec!["start:c1".to_string(), "end:c1".to_string()]
    );
}
