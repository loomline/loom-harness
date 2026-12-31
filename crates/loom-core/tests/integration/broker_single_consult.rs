use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, LoomError, Message,
    ModelEvent, PermissionBroker, PermissionDecision, PermissionPolicy, PermissionRequest, Tool,
    ToolCallPayload, ToolContext, ToolGate, ToolResult,
};
use loom_testing::ScriptedProvider;

fn provider_with_call() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-1", "echo", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]))
}

struct EchoTool {
    executed: Arc<AtomicBool>,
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

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.executed.store(true, Ordering::SeqCst);
        ToolResult::text("echo result")
    }
}

struct AskHook;

#[async_trait]
impl Hook for AskHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        Ok(ToolGate::Ask {
            reason: "hook asks".into(),
        })
    }
}

struct CountingBroker {
    decision: PermissionDecision,
    requests: Mutex<Vec<PermissionRequest>>,
}

impl CountingBroker {
    fn new(decision: PermissionDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait]
impl PermissionBroker for CountingBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.requests.lock().unwrap().push(request.clone());
        self.decision.clone()
    }
}

struct Policy {
    decision: PermissionDecision,
}

impl PermissionPolicy for Policy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        self.decision.clone()
    }
}

fn run(agent: &Agent) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn tool_result_text(events: &[AgentEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                ..
            } if tool_call_id == "call-1" => Some(
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .expect("tool execution end")
}

#[test]
fn hook_ask_and_policy_ask_consult_broker_once() {
    let executed = Arc::new(AtomicBool::new(false));
    let broker = CountingBroker::new(PermissionDecision::allow());
    let agent = Agent::builder(provider_with_call(), "m")
        .tool(Arc::new(EchoTool {
            executed: executed.clone(),
        }))
        .hook(Arc::new(AskHook))
        .permission_policy(Arc::new(Policy {
            decision: PermissionDecision::ask("policy asks"),
        }))
        .permission_broker(broker.clone())
        .build();

    let events = run(&agent);

    assert!(executed.load(Ordering::SeqCst));
    assert_eq!(
        broker.count(),
        1,
        "broker must be consulted exactly once for a combined hook+policy ask"
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    ));
}

#[test]
fn hook_ask_with_missing_broker_reports_combined_reason() {
    let executed = Arc::new(AtomicBool::new(false));
    let agent = Agent::builder(provider_with_call(), "m")
        .tool(Arc::new(EchoTool {
            executed: executed.clone(),
        }))
        .hook(Arc::new(AskHook))
        .permission_policy(Arc::new(Policy {
            decision: PermissionDecision::ask("policy asks"),
        }))
        .build();

    let events = run(&agent);

    assert!(!executed.load(Ordering::SeqCst));
    let text = tool_result_text(&events);
    assert!(
        text.contains("hook asks") && text.contains("policy asks"),
        "combined reason should mention both asks, got: {text}"
    );
}

#[test]
fn policy_deny_short_circuits_before_broker_for_hook_ask() {
    let executed = Arc::new(AtomicBool::new(false));
    let broker = CountingBroker::new(PermissionDecision::allow());
    let agent = Agent::builder(provider_with_call(), "m")
        .tool(Arc::new(EchoTool {
            executed: executed.clone(),
        }))
        .hook(Arc::new(AskHook))
        .permission_policy(Arc::new(Policy {
            decision: PermissionDecision::deny("policy no"),
        }))
        .permission_broker(broker.clone())
        .build();

    let events = run(&agent);

    assert!(!executed.load(Ordering::SeqCst));
    assert_eq!(
        broker.count(),
        0,
        "policy deny must win without consulting the broker"
    );
    assert_eq!(tool_result_text(&events), "tool call denied: policy no");
}
