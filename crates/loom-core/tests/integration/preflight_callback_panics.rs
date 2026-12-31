use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorPhase, Message,
    ModelEvent, PermissionBroker, PermissionDecision, PermissionPolicy, PermissionRequest, Tool,
    ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct TestTool {
    panic_on: Option<&'static str>,
}

#[async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        "test_tool"
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        if self.panic_on == Some("parameters") {
            panic!("parameters panic");
        }
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<Duration> {
        if self.panic_on == Some("timeout") {
            panic!("timeout panic");
        }
        None
    }

    fn execution_mode(&self) -> loom_core::ExecutionMode {
        if self.panic_on == Some("execution_mode") {
            panic!("execution_mode panic");
        }
        loom_core::ExecutionMode::Parallel
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct PanicPolicy;

impl PermissionPolicy for PanicPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        panic!("policy panic");
    }
}

struct AskPolicy;

impl PermissionPolicy for AskPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::ask("need approval")
    }
}

struct PanicBroker;

#[async_trait]
impl PermissionBroker for PanicBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        panic!("broker panic");
    }
}

fn run_with(
    tool: Arc<dyn Tool>,
    policy: Option<Arc<dyn PermissionPolicy>>,
    broker: Option<Arc<dyn PermissionBroker>>,
) -> Vec<AgentEvent> {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "test_tool", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut builder = Agent::builder(provider, "m").tool(tool);
    if let Some(policy) = policy {
        builder = builder.permission_policy(policy);
    }
    if let Some(broker) = broker {
        builder = builder.permission_broker(broker);
    }
    let agent = builder.build();
    block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn assert_tool_failed_cleanly(events: &[AgentEvent]) {
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let failed = events.iter().any(|event| {
        matches!(
            event,
            AgentEvent::ToolExecutionEnd {
                tool_name,
                is_error: true,
                ..
            } if tool_name == "test_tool"
        )
    });
    assert!(failed, "expected failing tool result, got {events:?}");
}

#[test]
fn panicking_policy_fails_closed_without_unwinding() {
    let events = run_with(
        Arc::new(TestTool { panic_on: None }),
        Some(Arc::new(PanicPolicy)),
        None,
    );
    assert_tool_failed_cleanly(&events);
}

#[test]
fn panicking_broker_fails_closed_without_unwinding() {
    let events = run_with(
        Arc::new(TestTool { panic_on: None }),
        Some(Arc::new(AskPolicy)),
        Some(Arc::new(PanicBroker)),
    );
    assert_tool_failed_cleanly(&events);
}

fn assert_run_failed_cleanly(events: &[AgentEvent]) {
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    let error = events.iter().find_map(|event| match event {
        AgentEvent::Error { error } => Some(error),
        _ => None,
    });
    assert_eq!(error.and_then(|error| error.phase), Some(ErrorPhase::Tool));
}

#[test]
fn panicking_parameters_fails_closed_without_unwinding() {
    let events = run_with(
        Arc::new(TestTool {
            panic_on: Some("parameters"),
        }),
        None,
        None,
    );
    assert_run_failed_cleanly(&events);
}

#[test]
fn panicking_timeout_fails_closed_without_unwinding() {
    let events = run_with(
        Arc::new(TestTool {
            panic_on: Some("timeout"),
        }),
        None,
        None,
    );
    assert_run_failed_cleanly(&events);
}

#[test]
fn panicking_execution_mode_fails_closed_without_unwinding() {
    let events = run_with(
        Arc::new(TestTool {
            panic_on: Some("execution_mode"),
        }),
        None,
        None,
    );
    assert_run_failed_cleanly(&events);
}
