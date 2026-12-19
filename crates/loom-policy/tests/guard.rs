use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ExecutionMode, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest, Tool, ToolContext, ToolResult,
};
use loom_policy::{GuardedTool, PermissionRule, PolicyEngine};
use serde_json::{Value, json};

struct EchoTool {
    read_only: bool,
    concurrency_safe: bool,
    timeout: Option<Duration>,
    execution_mode: ExecutionMode,
}

impl EchoTool {
    fn new() -> Self {
        Self {
            read_only: false,
            concurrency_safe: true,
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
        }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echoes arguments"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.execution_mode
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn is_concurrency_safe(&self) -> bool {
        self.concurrency_safe
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("ran: {args}"))
    }
}

struct FixedPolicy(PermissionDecision);

impl PermissionPolicy for FixedPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        self.0.clone()
    }
}

fn context() -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: "echo".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

#[test]
fn allow_executes_inner_tool() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool::new());
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::BYPASS));
    let result = block_on_tool(&tool, json!({ "x": 1 }));
    assert!(!result.is_error);
    assert_eq!(
        result.content[0],
        loom_core::ContentBlock::text("ran: {\"x\":1}")
    );
}

#[test]
fn deny_produces_error_result() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool::new());
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::deny("nope")));
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::DEFAULT));
    let result = block_on_tool(&tool, json!({}));
    assert!(result.is_error);
    assert_eq!(
        result.content[0],
        loom_core::ContentBlock::text("tool call denied: nope")
    );
}

#[test]
fn ask_fails_closed_with_approval_message() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool::new());
    let engine: Arc<dyn PermissionPolicy> = Arc::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
            PermissionRule::new("echo", PermissionDecision::ask("confirm echo")),
        ),
    );
    let tool = GuardedTool::new(inner, engine, PermissionMode::new(PermissionMode::DEFAULT));
    let result = block_on_tool(&tool, json!({}));
    assert!(result.is_error);
    assert_eq!(
        result.content[0],
        loom_core::ContentBlock::text("tool call denied: approval required: confirm echo")
    );
}

#[test]
fn forwards_tool_metadata() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool {
        read_only: true,
        concurrency_safe: false,
        timeout: Some(Duration::from_secs(5)),
        execution_mode: ExecutionMode::Sequential,
    });
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::DEFAULT));
    assert_eq!(tool.name(), "echo");
    assert_eq!(tool.description(), "echoes arguments");
    assert_eq!(tool.parameters(), json!({ "type": "object" }));
    assert_eq!(tool.timeout(), Some(Duration::from_secs(5)));
    assert_eq!(tool.execution_mode(), ExecutionMode::Sequential);
    assert!(tool.is_read_only());
    assert!(!tool.is_concurrency_safe());
    let spec = tool.spec();
    assert_eq!(spec.name, "echo");
    assert_eq!(spec.timeout, Some(Duration::from_secs(5)));
    assert_eq!(spec.execution_mode, ExecutionMode::Sequential);
}

fn block_on_tool(tool: &GuardedTool, args: Value) -> ToolResult {
    futures::executor::block_on(tool.execute(args, context()))
}
