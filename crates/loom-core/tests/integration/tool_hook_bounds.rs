use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use futures::future::Either;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Hook, LoomError,
    Message, ModelEvent, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct EchoTool {
    timeout: Option<Duration>,
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echo tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct HangingAfterHook;

#[async_trait]
impl Hook for HangingAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &loom_core::ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<loom_core::ToolResultAction, LoomError> {
        futures::future::pending::<()>().await;
        Ok(loom_core::ToolResultAction::Continue)
    }
}

fn echo_provider() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "echo", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]))
}

fn run_bounded(agent: &Agent, cancel: CancellationToken) -> Vec<AgentEvent> {
    let run = agent
        .start(vec![], "go", cancel)
        .unwrap()
        .0
        .collect::<Vec<_>>();
    let guard = futures_timer::Delay::new(Duration::from_millis(500));
    futures::pin_mut!(run, guard);
    match block_on(futures::future::select(run, guard)) {
        Either::Left((events, _)) => events,
        Either::Right(_) => {
            panic!("tool call hung while after_tool_call was pending")
        }
    }
}

fn tool_end(events: &[AgentEvent]) -> ToolResult {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result.clone()),
            _ => None,
        })
        .expect("tool execution end event")
}

#[test]
fn after_tool_call_is_bounded_by_tool_timeout() {
    let timeout = Duration::from_millis(30);
    let agent = Agent::builder(echo_provider(), "m")
        .tool(Arc::new(EchoTool {
            timeout: Some(timeout),
        }))
        .hook(Arc::new(HangingAfterHook))
        .build();

    let events = run_bounded(&agent, CancellationToken::new());

    let result = tool_end(&events);
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::ToolTimeout));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

struct BlockThenCancelTool {
    timeout: Duration,
}

#[async_trait]
impl Tool for BlockThenCancelTool {
    fn name(&self) -> &str {
        "blocker"
    }

    fn description(&self) -> &str {
        "blocks past its timeout, then cancels its call token"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        std::thread::sleep(Duration::from_millis(40));
        ctx.cancel.cancel();
        futures::future::pending::<()>().await;
        ToolResult::text("unreachable")
    }
}

#[test]
fn cancellation_wins_when_timeout_and_cancel_are_ready_together() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("c1", "blocker", json!({}))]),
    )]]));
    let cancel = CancellationToken::new();
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(BlockThenCancelTool {
            timeout: Duration::from_millis(10),
        }))
        .build();

    let events = run_bounded(&agent, cancel);

    assert_eq!(
        tool_end(&events).error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
}

struct BlockThenCancelAfterHook;

#[async_trait]
impl Hook for BlockThenCancelAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &loom_core::ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<loom_core::ToolResultAction, LoomError> {
        std::thread::sleep(Duration::from_millis(40));
        call.cancel.cancel();
        futures::future::pending::<()>().await;
        Ok(loom_core::ToolResultAction::Continue)
    }
}

#[test]
fn after_tool_call_timeout_prefers_cancellation() {
    let agent = Agent::builder(echo_provider(), "m")
        .tool(Arc::new(EchoTool {
            timeout: Some(Duration::from_millis(10)),
        }))
        .hook(Arc::new(BlockThenCancelAfterHook))
        .build();

    let events = run_bounded(&agent, CancellationToken::new());

    assert_eq!(
        tool_end(&events).error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
}

#[test]
fn after_tool_call_is_bounded_by_cancellation() {
    let agent = Agent::builder(echo_provider(), "m")
        .tool(Arc::new(EchoTool { timeout: None }))
        .hook(Arc::new(HangingAfterHook))
        .build();
    let cancel = CancellationToken::new();
    let cancel_later = cancel.clone();
    let run = agent
        .start(vec![], "go", cancel)
        .unwrap()
        .0
        .collect::<Vec<_>>();
    let canceller = async move {
        futures_timer::Delay::new(Duration::from_millis(20)).await;
        cancel_later.cancel();
    };
    let combined = async {
        let (events, ()) = futures::future::join(run, canceller).await;
        events
    };
    let guard = futures_timer::Delay::new(Duration::from_millis(500));
    futures::pin_mut!(combined, guard);
    let events = match block_on(futures::future::select(combined, guard)) {
        Either::Left((events, _)) => events,
        Either::Right(_) => {
            panic!("tool call ignored cancellation while after_tool_call was pending")
        }
    };

    assert_eq!(
        tool_end(&events).error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
}
