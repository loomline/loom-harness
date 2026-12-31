use loom_testing::ScriptedProvider;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, LoomError, Message,
    ModelEvent, ModelRequest, PermissionBroker, PermissionDecision, PermissionMode,
    PermissionPolicy, PermissionRequest, Tool, ToolCallPayload, ToolContext, ToolGate, ToolResult,
    ToolResultAction, Verdict,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn provider_with_call(call_id: &str, tool_name: &str, arguments: Value) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(call_id, tool_name, arguments),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]))
}

fn run_all(agent: &Agent, input: &str) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(vec![], input, cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn tool_result(events: &[AgentEvent], call_id: &str) -> ToolResult {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                ..
            } if tool_call_id == call_id => Some(result.clone()),
            _ => None,
        })
        .expect("tool execution end event")
}

fn assert_completed(events: &[AgentEvent]) {
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

struct TestTool {
    name: &'static str,
    read_only: bool,
    executed: Arc<AtomicBool>,
    received: Arc<Mutex<Vec<Value>>>,
}

struct TestToolHandle {
    executed: Arc<AtomicBool>,
    received: Arc<Mutex<Vec<Value>>>,
}

impl TestToolHandle {
    fn was_executed(&self) -> bool {
        self.executed.load(Ordering::SeqCst)
    }

    fn received(&self) -> Vec<Value> {
        self.received.lock().unwrap().clone()
    }
}

fn test_tool(name: &'static str, read_only: bool) -> (Arc<TestTool>, TestToolHandle) {
    let executed = Arc::new(AtomicBool::new(false));
    let received = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(TestTool {
        name,
        read_only,
        executed: executed.clone(),
        received: received.clone(),
    });
    let handle = TestToolHandle { executed, received };
    (tool, handle)
}

#[async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.executed.store(true, Ordering::SeqCst);
        self.received.lock().unwrap().push(args);
        ToolResult::text(format!("executed {}", self.name))
    }
}

/// Tool relying on the trait's default capability flags.
struct PlainTool;

#[async_trait]
impl Tool for PlainTool {
    fn name(&self) -> &str {
        "plain"
    }

    fn description(&self) -> &str {
        "plain tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("plain result")
    }
}

struct StaticPolicy {
    decision: PermissionDecision,
    requests: Mutex<Vec<PermissionRequest>>,
}

impl StaticPolicy {
    fn new(decision: PermissionDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<PermissionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl PermissionPolicy for StaticPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        self.requests.lock().unwrap().push(request.clone());
        self.decision.clone()
    }
}

struct StaticBroker {
    decision: PermissionDecision,
    requests: Mutex<Vec<PermissionRequest>>,
}

impl StaticBroker {
    fn new(decision: PermissionDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<PermissionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl PermissionBroker for StaticBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.requests.lock().unwrap().push(request.clone());
        self.decision.clone()
    }
}

struct PendingBroker;

#[async_trait]
impl PermissionBroker for PendingBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

struct FixedToolHook {
    decision: ToolGate,
    rewrite: Option<(String, Value)>,
}

#[async_trait]
impl Hook for FixedToolHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if let Some((name, arguments)) = &self.rewrite {
            call.tool_name = name.clone();
            call.arguments = arguments.clone();
        }
        Ok(self.decision.clone())
    }
}

struct FixedModelHook {
    decision: Verdict,
}

#[async_trait]
impl Hook for FixedModelHook {
    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        Ok(self.decision.clone())
    }
}

struct CountingAfterHook {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Hook for CountingAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResultAction::Continue)
    }
}

// ---------------------------------------------------------------------------
// Value types and serde
// ---------------------------------------------------------------------------

#[test]
fn permission_mode_serde_default_and_conversions() {
    assert_eq!(PermissionMode::DEFAULT, "default");
    assert_eq!(PermissionMode::ACCEPT_EDITS, "accept-edits");
    assert_eq!(PermissionMode::GUARDED, "guarded");
    assert_eq!(PermissionMode::BYPASS, "bypass");
    assert_eq!(PermissionMode::DONT_ASK, "dont-ask");
    assert_eq!(
        PermissionMode::BUILTIN_MODES,
        ["default", "accept-edits", "guarded", "dont-ask", "bypass"]
    );

    let default = PermissionMode::default();
    assert_eq!(default, PermissionMode::new("default"));
    assert_eq!(default.as_str(), "default");
    assert_eq!(default.to_string(), "default");

    assert_eq!(
        PermissionMode::from("accept-edits").as_str(),
        "accept-edits"
    );
    assert_eq!(
        PermissionMode::from("bypass".to_string()).as_str(),
        "bypass"
    );
    assert_eq!(PermissionMode::from("custom-mode").as_str(), "custom-mode");

    // Transparent newtype: serializes as a bare JSON string.
    let value = serde_json::to_value(PermissionMode::new("dont-ask")).unwrap();
    assert_eq!(value, json!("dont-ask"));
    let back: PermissionMode = serde_json::from_value(json!("custom-mode")).unwrap();
    assert_eq!(back, PermissionMode::new("custom-mode"));
}

#[test]
fn permission_decision_and_request_serde() {
    assert_eq!(PermissionDecision::allow(), PermissionDecision::Allow);
    assert_eq!(
        PermissionDecision::ask("confirm"),
        PermissionDecision::Ask {
            reason: "confirm".into(),
            approval_mode: loom_core::ApprovalMode::Standard,
            execution_scope: None,
            execution_scope_label: None,
        }
    );
    let user_once = PermissionDecision::ask_user_once("danger")
        .with_execution_scope(Some("sandbox:seatbelt".into()), Some("Sandbox".into()));
    let user_once_json = serde_json::to_value(&user_once).unwrap();
    assert_eq!(
        user_once_json,
        json!({
            "type": "ask",
            "reason": "danger",
            "approval_mode": "user_once",
            "execution_scope": "sandbox:seatbelt",
            "execution_scope_label": "Sandbox",
        })
    );
    assert_eq!(
        serde_json::from_value::<PermissionDecision>(user_once_json).unwrap(),
        user_once
    );
    assert_eq!(
        PermissionDecision::deny("blocked"),
        PermissionDecision::Deny {
            reason: "blocked".into()
        }
    );

    let allow = serde_json::to_value(PermissionDecision::allow()).unwrap();
    assert_eq!(allow, json!({"type": "allow"}));
    let ask = serde_json::to_value(PermissionDecision::ask("confirm")).unwrap();
    assert_eq!(ask, json!({"type": "ask", "reason": "confirm"}));
    let deny = serde_json::to_value(PermissionDecision::deny("blocked")).unwrap();
    assert_eq!(deny, json!({"type": "deny", "reason": "blocked"}));

    for decision in [
        PermissionDecision::allow(),
        PermissionDecision::ask("confirm"),
        PermissionDecision::deny("blocked"),
    ] {
        let encoded = serde_json::to_value(&decision).unwrap();
        let decoded: PermissionDecision = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, decision);
    }

    let request = PermissionRequest::new(
        "call-1",
        "bash",
        json!({"cmd": "ls"}),
        PermissionMode::from("default"),
        false,
    );
    assert_eq!(request.call_id, "call-1");
    assert_eq!(request.tool_name, "bash");
    assert_eq!(request.arguments, json!({"cmd": "ls"}));
    assert_eq!(request.mode, PermissionMode::default());
    assert!(!request.is_read_only);

    let encoded = serde_json::to_value(&request).unwrap();
    let decoded: PermissionRequest = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, request);

    // is_read_only defaults to false when absent.
    let minimal: PermissionRequest = serde_json::from_value(json!({
        "call_id": "c",
        "tool_name": "read",
        "arguments": {},
        "mode": "default"
    }))
    .unwrap();
    assert!(!minimal.is_read_only);
}

#[test]
fn tool_capability_defaults_and_overrides() {
    let plain = PlainTool;
    assert!(!plain.is_read_only());
    assert!(plain.is_concurrency_safe());
    let (read_only, _) = test_tool("reader", true);
    assert!(read_only.is_read_only());
}

// ---------------------------------------------------------------------------
// Policy gating
// ---------------------------------------------------------------------------

#[test]
fn policy_allow_executes_tool() {
    let provider = provider_with_call("call-1", "echo", json!({"x": 1}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::allow());
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_mode(PermissionMode::from("accept-edits"))
        .permission_policy(policy.clone())
        .build();

    let events = run_all(&agent, "go");

    assert!(handle.was_executed());
    assert_eq!(handle.received(), vec![json!({"x": 1})]);
    let result = tool_result(&events, "call-1");
    assert!(!result.is_error);
    assert_eq!(result_text(&result), "executed echo");
    assert_completed(&events);

    let requests = policy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].call_id, "call-1");
    assert_eq!(requests[0].tool_name, "echo");
    assert_eq!(requests[0].arguments, json!({"x": 1}));
    assert_eq!(requests[0].mode, PermissionMode::from("accept-edits"));
    assert!(!requests[0].is_read_only);
    assert!(!requests[0].operation_id.is_empty());
    assert_eq!(
        requests[0].execution.operation_id.as_deref(),
        Some(requests[0].operation_id.as_str())
    );
    assert_eq!(
        requests[0].argument_digest,
        loom_core::canonical_arguments_digest(&json!({"x": 1}))
    );
}

#[test]
fn policy_deny_skips_tool_and_returns_denied_result() {
    let provider = provider_with_call("call-1", "echo", json!({"x": 1}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::deny("nope"));
    let after_calls = Arc::new(AtomicUsize::new(0));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_policy(policy)
        .hook(Arc::new(CountingAfterHook {
            calls: after_calls.clone(),
        }))
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(result_text(&result), "tool call denied: nope");
    assert_eq!(after_calls.load(Ordering::SeqCst), 0);
    assert_completed(&events);
}

#[test]
fn policy_ask_with_broker_allow_executes_and_broker_sees_request() {
    let provider = provider_with_call("call-1", "echo", json!({"x": 2}));
    let (tool, handle) = test_tool("echo", true);
    let policy = StaticPolicy::new(PermissionDecision::ask("needs approval"));
    let broker = StaticBroker::new(PermissionDecision::allow());
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_mode(PermissionMode::from("default"))
        .permission_policy(policy.clone())
        .permission_broker(broker.clone())
        .build();

    let events = run_all(&agent, "go");

    assert!(handle.was_executed());
    let result = tool_result(&events, "call-1");
    assert!(!result.is_error);
    assert_eq!(result_text(&result), "executed echo");
    assert_completed(&events);

    let policy_reqs = policy.requests();
    let broker_reqs = broker.requests();
    assert_eq!(policy_reqs.len(), 1);
    assert_eq!(broker_reqs.len(), 1);
    assert_eq!(policy_reqs[0].reason, None);
    let mut expected_broker_req = policy_reqs[0].clone();
    expected_broker_req.reason = Some(loom_core::ApprovalReason::PolicyMessage {
        detail: "needs approval".into(),
    });
    assert_eq!(broker_reqs[0], expected_broker_req);
    assert_eq!(policy_reqs[0].call_id, "call-1");
    assert_eq!(policy_reqs[0].tool_name, "echo");
    assert_eq!(policy_reqs[0].arguments, json!({"x": 2}));
    assert_eq!(policy_reqs[0].mode, PermissionMode::from("default"));
    assert!(policy_reqs[0].is_read_only);
    assert!(!policy_reqs[0].operation_id.is_empty());
    assert_eq!(
        policy_reqs[0].argument_digest,
        loom_core::canonical_arguments_digest(&json!({"x": 2}))
    );
}

#[test]
fn policy_ask_with_broker_deny_denies() {
    let provider = provider_with_call("call-1", "echo", json!({}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::ask("needs approval"));
    let broker = StaticBroker::new(PermissionDecision::deny("broker said no"));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_policy(policy)
        .permission_broker(broker.clone())
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(result_text(&result), "tool call denied: broker said no");
    assert_eq!(broker.requests().len(), 1);
    assert_completed(&events);
}

#[test]
fn policy_ask_without_broker_fails_closed() {
    let provider = provider_with_call("call-1", "echo", json!({}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::ask("needs approval"));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_policy(policy)
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(
        result_text(&result),
        "tool call denied: approval required: needs approval"
    );
    assert_completed(&events);
}

#[test]
fn broker_returning_ask_is_fail_closed_deny() {
    let provider = provider_with_call("call-1", "echo", json!({}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::ask("needs approval"));
    let broker = StaticBroker::new(PermissionDecision::ask("still unsure"));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_policy(policy)
        .permission_broker(broker)
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(
        result_text(&result),
        "tool call denied: approval required: still unsure"
    );
    assert_completed(&events);
}

#[test]
fn policy_sees_post_hook_rewritten_call_and_read_only_override() {
    let provider = provider_with_call("call-1", "alias", json!({"old": true}));
    let (alias_tool, _) = test_tool("alias", false);
    let (tool, handle) = test_tool("reader", true);
    let policy = StaticPolicy::new(PermissionDecision::allow());
    let hook = FixedToolHook {
        decision: ToolGate::Allow,
        rewrite: Some(("reader".into(), json!({"path": "rewritten"}))),
    };
    let agent = Agent::builder(provider, "m")
        .tool(alias_tool)
        .tool(tool)
        .permission_policy(policy.clone())
        .hook(Arc::new(hook))
        .build();

    let events = run_all(&agent, "go");

    assert!(handle.was_executed());
    assert_eq!(handle.received(), vec![json!({"path": "rewritten"})]);
    let result = tool_result(&events, "call-1");
    assert!(!result.is_error);
    assert_completed(&events);

    let requests = policy.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "reader");
    assert_eq!(requests[0].arguments, json!({"path": "rewritten"}));
    assert!(requests[0].is_read_only);
}

// ---------------------------------------------------------------------------
// Hook Ask and model hooks
// ---------------------------------------------------------------------------

#[test]
fn hook_tool_ask_with_broker_allow_executes() {
    let provider = provider_with_call("call-1", "echo", json!({"x": 3}));
    let (tool, handle) = test_tool("echo", true);
    let broker = StaticBroker::new(PermissionDecision::allow());
    let hook = FixedToolHook {
        decision: ToolGate::Ask {
            reason: "hook asks".into(),
        },
        rewrite: Some(("echo".into(), json!({"x": 4}))),
    };
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_mode(PermissionMode::from("bypass"))
        .permission_broker(broker.clone())
        .hook(Arc::new(hook))
        .build();

    let events = run_all(&agent, "go");

    assert!(handle.was_executed());
    assert_eq!(handle.received(), vec![json!({"x": 4})]);
    let result = tool_result(&events, "call-1");
    assert!(!result.is_error);
    assert_completed(&events);

    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].call_id, "call-1");
    assert_eq!(requests[0].tool_name, "echo");
    assert_eq!(requests[0].arguments, json!({"x": 4}));
    assert_eq!(requests[0].mode, PermissionMode::from("bypass"));
    assert!(requests[0].is_read_only);
    assert!(!requests[0].operation_id.is_empty());
}

#[test]
fn hook_tool_ask_with_broker_deny_or_ask_or_missing_denies() {
    let cases = [
        (
            Some(PermissionDecision::deny("broker no")),
            "tool call denied: broker no",
        ),
        (
            Some(PermissionDecision::ask("broker unsure")),
            "tool call denied: approval required: broker unsure",
        ),
        (None, "tool call denied: approval required: hook asks"),
    ];
    for (broker_decision, expected) in cases {
        let provider = provider_with_call("call-1", "echo", json!({}));
        let (tool, handle) = test_tool("echo", false);
        let mut builder = Agent::builder(provider, "m")
            .tool(tool)
            .hook(Arc::new(FixedToolHook {
                decision: ToolGate::Ask {
                    reason: "hook asks".into(),
                },
                rewrite: None,
            }));
        if let Some(decision) = broker_decision {
            builder = builder.permission_broker(StaticBroker::new(decision));
        }
        let events = run_all(&builder.build(), "go");

        assert!(!handle.was_executed(), "expected deny for {expected}");
        let result = tool_result(&events, "call-1");
        assert!(result.is_error);
        assert_eq!(result_text(&result), expected);
        assert_completed(&events);
    }
}

struct IntSchemaTool {
    read_only: bool,
    executed: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for IntSchemaTool {
    fn name(&self) -> &str {
        "int_tool"
    }

    fn description(&self) -> &str {
        "integer schema tool"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"],
            "additionalProperties": false,
        })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.executed.store(true, Ordering::SeqCst);
        ToolResult::text("ran int_tool")
    }
}

#[test]
fn hook_tool_ask_with_unknown_rewrite_does_not_call_broker() {
    let provider = provider_with_call("call-1", "echo", json!({"x": 1}));
    let (tool, handle) = test_tool("echo", false);
    let broker = StaticBroker::new(PermissionDecision::allow());
    let hook = FixedToolHook {
        decision: ToolGate::Ask {
            reason: "hook asks".into(),
        },
        rewrite: Some(("ghost".into(), json!({}))),
    };
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_broker(broker.clone())
        .hook(Arc::new(hook))
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    assert!(
        broker.requests().is_empty(),
        "broker must not run before rewritten tool resolution"
    );
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(
        result.error_kind_of(),
        Some(loom_core::ErrorKind::InvalidRequest)
    );
    assert_eq!(result_text(&result), "unknown tool: ghost");
    assert_completed(&events);
}

#[test]
fn hook_tool_ask_with_invalid_rewrite_does_not_call_broker() {
    let provider = provider_with_call("call-1", "echo", json!({}));
    let (tool, handle) = test_tool("echo", false);
    let broker = StaticBroker::new(PermissionDecision::allow());
    let hook = FixedToolHook {
        decision: ToolGate::Ask {
            reason: "hook asks".into(),
        },
        rewrite: Some(("echo".into(), json!("not-an-object"))),
    };
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_broker(broker.clone())
        .hook(Arc::new(hook))
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    assert!(
        broker.requests().is_empty(),
        "broker must not run before rewritten arguments are validated"
    );
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(
        result.error_kind_of(),
        Some(loom_core::ErrorKind::InvalidRequest)
    );
    assert!(
        result_text(&result).starts_with("invalid arguments for tool `echo`: "),
        "unexpected result: {}",
        result_text(&result)
    );
    assert_completed(&events);
}

#[test]
fn hook_tool_ask_broker_observes_validated_rewrite_and_effective_read_only() {
    let provider = provider_with_call("call-1", "int_tool", json!({"count": 1}));
    let executed = Arc::new(AtomicBool::new(false));
    let tool = Arc::new(IntSchemaTool {
        read_only: true,
        executed: executed.clone(),
    });
    let broker = StaticBroker::new(PermissionDecision::allow());
    let hook = FixedToolHook {
        decision: ToolGate::Ask {
            reason: "hook asks".into(),
        },
        rewrite: Some(("int_tool".into(), json!({"count": "7"}))),
    };
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_broker(broker.clone())
        .hook(Arc::new(hook))
        .build();

    let events = run_all(&agent, "go");

    assert!(executed.load(Ordering::SeqCst));
    assert_completed(&events);
    let requests = broker.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].call_id, "call-1");
    assert_eq!(requests[0].tool_name, "int_tool");
    assert_eq!(requests[0].arguments, json!({"count": 7}));
    assert_eq!(requests[0].mode, PermissionMode::default());
    assert!(requests[0].is_read_only);
    assert!(!requests[0].operation_id.is_empty());
}

#[test]
fn hook_tool_ask_with_broker_allow_still_applies_policy() {
    let provider = provider_with_call("call-1", "echo", json!({}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::deny("policy no"));
    let broker = StaticBroker::new(PermissionDecision::allow());
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_policy(policy)
        .permission_broker(broker)
        .hook(Arc::new(FixedToolHook {
            decision: ToolGate::Ask {
                reason: "hook asks".into(),
            },
            rewrite: None,
        }))
        .build();

    let events = run_all(&agent, "go");

    assert!(!handle.was_executed());
    let result = tool_result(&events, "call-1");
    assert!(result.is_error);
    assert_eq!(result_text(&result), "tool call denied: policy no");
    assert_completed(&events);
}

#[test]
fn hook_model_ask_fails_closed() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FixedModelHook {
            decision: Verdict::Ask {
                reason: "model approval".into(),
            },
        }))
        .build();

    let events = run_all(&agent, "hi");

    assert_eq!(events.len(), 3);
    assert_eq!(events[0], AgentEvent::AgentStart);
    match &events[1] {
        AgentEvent::Error { error } => {
            assert_eq!(error.kind, loom_core::ErrorKind::Permission);
            assert!(!error.retryable, "hook denial must not be retryable");
            assert_eq!(
                error.message,
                "model call denied: approval required: model approval"
            );
        }
        other => panic!("expected error event, got {other:?}"),
    }
    assert_eq!(
        events[2],
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Error,
        }
    );
    assert!(provider.requests().is_empty());
}

// ---------------------------------------------------------------------------
// Cancellation and default behavior
// ---------------------------------------------------------------------------

#[test]
fn cancellation_while_waiting_for_broker_ends_cancelled() {
    let provider = provider_with_call("call-1", "echo", json!({}));
    let (tool, handle) = test_tool("echo", false);
    let policy = StaticPolicy::new(PermissionDecision::ask("needs approval"));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_policy(policy)
        .permission_broker(Arc::new(PendingBroker))
        .build();

    let cancel = CancellationToken::new();
    let (mut run, _steer) = agent.start(vec![], "go", cancel.clone()).unwrap();
    loop {
        match block_on(run.next()) {
            Some(AgentEvent::ToolExecutionStart { .. }) => {
                cancel.cancel();
                break;
            }
            Some(AgentEvent::AgentEnd { .. }) => panic!("run ended before tool started"),
            Some(_) => {}
            None => panic!("run ended prematurely"),
        }
    }

    let rest: Vec<AgentEvent> = block_on(run.collect());
    let end = rest
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } => Some((tool_call_id.clone(), result.clone(), *is_error)),
            _ => None,
        })
        .expect("started call must be closed on cancellation");
    assert_eq!(end.0, "call-1");
    assert!(end.2);
    assert_eq!(end.1.error_kind_of(), Some(loom_core::ErrorKind::Cancelled));
    assert!(rest.contains(&AgentEvent::TurnEnd { turn: 1 }));
    assert_eq!(
        rest.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert!(!handle.was_executed());
}

#[test]
fn no_policy_preserves_existing_tool_execution_behavior() {
    let provider = provider_with_call("call-1", "plain", json!({"k": "v"}));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(PlainTool))
        .build();

    let events = run_all(&agent, "go");

    let result = tool_result(&events, "call-1");
    assert!(!result.is_error);
    assert_eq!(result_text(&result), "plain result");
    assert_completed(&events);
}

#[test]
fn tool_exec_populates_reason_approval_mode_and_execution_scope_for_broker() {
    struct ScopePolicy {
        decision: PermissionDecision,
    }
    impl PermissionPolicy for ScopePolicy {
        fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
            self.decision.clone()
        }
    }
    struct CapturingBroker {
        captured: Arc<Mutex<Option<PermissionRequest>>>,
    }
    #[async_trait]
    impl PermissionBroker for CapturingBroker {
        async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
            *self.captured.lock().unwrap() = Some(request.clone());
            PermissionDecision::allow()
        }
    }

    let captured = Arc::new(Mutex::new(None));
    let policy = Arc::new(ScopePolicy {
        decision: PermissionDecision::ask_user_once("dangerous command: rm -rf /")
            .with_execution_scope(Some("remote:ssh:prod-1".into()), Some("SSH prod-1".into())),
    });
    let broker = Arc::new(CapturingBroker {
        captured: Arc::clone(&captured),
    });
    let provider = provider_with_call("call-1", "plain", json!({"k": "v"}));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(PlainTool))
        .permission_policy(policy)
        .permission_broker(broker)
        .build();

    let events = run_all(&agent, "go");
    assert_completed(&events);

    let req = captured
        .lock()
        .unwrap()
        .clone()
        .expect("broker must receive permission request");
    assert_eq!(
        req.reason,
        Some(loom_core::ApprovalReason::PolicyMessage {
            detail: "dangerous command: rm -rf /".into(),
        })
    );
    assert_eq!(req.approval_mode, loom_core::ApprovalMode::UserOnce);
    assert_eq!(req.execution_scope.as_deref(), Some("remote:ssh:prod-1"));
    assert_eq!(req.execution_scope_label.as_deref(), Some("SSH prod-1"));
}

#[test]
fn tool_exec_populates_hook_ask_reason_for_broker() {
    struct AskHook;
    #[async_trait]
    impl loom_core::Hook for AskHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _payload: &mut loom_core::ToolCallPayload,
        ) -> Result<loom_core::ToolGate, loom_core::LoomError> {
            Ok(loom_core::ToolGate::Ask {
                reason: "hook requires review".into(),
            })
        }
    }
    struct CapturingBroker {
        captured: Arc<Mutex<Option<PermissionRequest>>>,
    }
    #[async_trait]
    impl PermissionBroker for CapturingBroker {
        async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
            *self.captured.lock().unwrap() = Some(request.clone());
            PermissionDecision::allow()
        }
    }

    let captured = Arc::new(Mutex::new(None));
    let mut hooks = loom_core::HookRegistry::new();
    hooks.add(Arc::new(AskHook));
    let provider = provider_with_call("call-1", "plain", json!({"k": "v"}));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(PlainTool))
        .hooks(hooks)
        .permission_broker(Arc::new(CapturingBroker {
            captured: Arc::clone(&captured),
        }))
        .build();

    let events = run_all(&agent, "go");
    assert_completed(&events);

    let req = captured
        .lock()
        .unwrap()
        .clone()
        .expect("broker must receive permission request");
    assert_eq!(
        req.reason,
        Some(loom_core::ApprovalReason::HookAsk {
            source: "hook requires review".into(),
        })
    );
    assert_eq!(req.approval_mode, loom_core::ApprovalMode::Standard);
}
