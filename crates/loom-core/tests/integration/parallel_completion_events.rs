use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use futures::future::Either;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, HookEvent, LoomError,
    Message, ModelEvent, Role, RunHandle, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct GatedTool {
    name: &'static str,
    slow: bool,
    release: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for GatedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "gated tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        if self.slow {
            // Bounded wait so a broken implementation fails instead of hanging.
            for _ in 0..200 {
                if self.release.load(Ordering::SeqCst) {
                    break;
                }
                futures_timer::Delay::new(Duration::from_millis(5)).await;
            }
        }
        ToolResult::text(self.name)
    }
}

struct ToolCallOrderHook {
    names: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for ToolCallOrderHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        if let HookEvent::ToolCallEnd { tool_name, .. } = event {
            self.names.lock().unwrap().push(tool_name.clone());
        }
        Ok(())
    }
}

enum Step {
    Event(Box<AgentEvent>),
    End,
    Timeout,
}

fn next_within(run: &mut RunHandle, ms: u64) -> Step {
    let next = run.next();
    let delay = futures_timer::Delay::new(Duration::from_millis(ms));
    futures::pin_mut!(next);
    futures::pin_mut!(delay);
    match block_on(futures::future::select(next, delay)) {
        Either::Left((Some(event), _)) => Step::Event(Box::new(event)),
        Either::Left((None, _)) => Step::End,
        Either::Right(_) => Step::Timeout,
    }
}

#[test]
fn parallel_tool_end_events_follow_completion_order_with_source_order_blocks() {
    let release = Arc::new(AtomicBool::new(false));
    let hook_order = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("id-a", "slow_a", json!({})),
            ContentBlock::tool_call("id-b", "fast_b", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(GatedTool {
            name: "slow_a",
            slow: true,
            release: release.clone(),
        }))
        .tool(Arc::new(GatedTool {
            name: "fast_b",
            slow: false,
            release: release.clone(),
        }))
        .hook(Arc::new(ToolCallOrderHook {
            names: hook_order.clone(),
        }))
        .build();
    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "go", cancel).unwrap();

    let mut events = Vec::new();
    loop {
        match next_within(&mut run, 300) {
            Step::Event(event) => {
                let event = *event;
                let is_fast_end = matches!(
                    &event,
                    AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == "fast_b"
                );
                events.push(event);
                if is_fast_end {
                    break;
                }
            }
            Step::End => panic!("run ended before fast tool end: {events:?}"),
            Step::Timeout => {
                release.store(true, Ordering::SeqCst);
                panic!(
                    "fast tool ToolExecutionEnd was delayed until the slow tool finished: {events:?}"
                );
            }
        }
    }
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == "slow_a"
        )),
        "slow tool must still be running when the fast end is emitted"
    );

    release.store(true, Ordering::SeqCst);
    events.extend(block_on(run.collect::<Vec<_>>()));

    let ends: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd { tool_name, .. } => Some(tool_name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec!["fast_b".to_string(), "slow_a".to_string()]);
    assert_eq!(
        *hook_order.lock().unwrap(),
        vec!["fast_b".to_string(), "slow_a".to_string()]
    );

    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    let ids: Vec<String> = tool_msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec!["id-a", "id-b"]);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}
