use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Hook, HookEvent,
    LoomError, Message, ModelEvent, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct CountingTool {
    name: &'static str,
    executed: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "counts executions"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.executed.fetch_add(1, Ordering::SeqCst);
        ToolResult::text("ran")
    }
}

struct CancelOnFirstToolStartHook {
    cancel: CancellationToken,
    hook_events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for CancelOnFirstToolStartHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        match event {
            HookEvent::ToolCallStart { tool_call_id, .. } => {
                self.hook_events
                    .lock()
                    .unwrap()
                    .push(format!("start:{tool_call_id}"));
                self.cancel.cancel();
            }
            HookEvent::ToolCallEnd { tool_call_id, .. } => {
                self.hook_events
                    .lock()
                    .unwrap()
                    .push(format!("end:{tool_call_id}"));
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn cancelled_preflight_emits_lifecycle_events_for_every_tool_result() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "a", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ]),
    )]]));
    let executed = Arc::new(AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(CountingTool {
            name: "a",
            executed: executed.clone(),
        }))
        .tool(Arc::new(CountingTool {
            name: "b",
            executed: executed.clone(),
        }))
        .hook(Arc::new(CancelOnFirstToolStartHook {
            cancel: cancel.clone(),
            hook_events: hook_events.clone(),
        }))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(executed.load(Ordering::SeqCst), 0);
    let result_ids: Vec<String> = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == loom_core::Role::Tool => Some(
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_call_id,
                            is_error,
                            ..
                        } => {
                            assert!(*is_error);
                            Some(tool_call_id.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .expect("tool result message");
    assert_eq!(result_ids, vec!["c1", "c2"]);

    let mut lifecycle = Vec::new();
    for event in &events {
        match event {
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => lifecycle.push(format!("start:{tool_call_id}:{tool_name}")),
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                assert_eq!(result.error_kind_of(), Some(ErrorKind::Cancelled));
                assert!(*is_error);
                lifecycle.push(format!("end:{tool_call_id}:{tool_name}"));
            }
            _ => {}
        }
    }
    assert_eq!(
        lifecycle,
        vec!["start:c1:a", "end:c1:a", "start:c2:b", "end:c2:b",],
        "every tool result must carry paired lifecycle events in source order"
    );
    assert_eq!(
        *hook_events.lock().unwrap(),
        vec!["start:c1".to_string(), "end:c1".to_string()],
        "synthetic unstarted calls must not notify tool call hooks"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
}
