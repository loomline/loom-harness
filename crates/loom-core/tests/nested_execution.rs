use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::ErrorKind;
use loom_core::hooks::ToolCallContext;
use loom_core::hooks::{Hook, HookDecision, HookRegistry, ToolCallPayload, ToolResultAction};
use loom_core::message::ToolResult;
use loom_core::middleware::{Middleware, ToolCallNext};
use loom_core::permission::{PermissionDecision, PermissionPolicy, PermissionRequest};
use loom_core::tool::{Tool, ToolAnnotations, ToolContext, ToolExposure, ToolOrigin};
use loom_core::toolkit::Toolkit;
use loom_testing::ScriptedProvider;

type RecordedCalls = Arc<Mutex<Vec<(Value, usize)>>>;

struct ProbeTool {
    name: &'static str,
    exposure: ToolExposure,
    calls: RecordedCalls,
}

#[async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "probe"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "value": { "type": "integer" } },
            "required": ["value"]
        })
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        Some("probe")
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.calls.lock().unwrap().push((args, ctx.nested_depth));
        ToolResult::text(format!("ok:{}", ctx.call_id))
    }
}

struct DeadlineTool {
    cancel: CancellationToken,
}

#[async_trait]
impl Tool for DeadlineTool {
    fn name(&self) -> &str {
        "wait"
    }

    fn description(&self) -> &str {
        "wait"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.cancel.cancel();
        ToolResult::error_kind(ErrorKind::Cancelled, "cancelled")
    }
}

struct DenyPolicy;

#[async_trait]
impl PermissionPolicy for DenyPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        if request.tool_name == "denied" {
            PermissionDecision::Deny {
                reason: "policy".into(),
            }
        } else {
            PermissionDecision::Allow
        }
    }
}

struct RecordHook {
    payloads: Arc<Mutex<Vec<ToolCallPayload>>>,
    after: Option<ToolResultAction>,
}

#[async_trait]
impl Hook for RecordHook {
    async fn before_tool_call_typed(
        &self,
        call: &mut ToolCallPayload,
    ) -> Result<HookDecision, loom_core::LoomError> {
        self.payloads.lock().unwrap().push(call.clone());
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call_action(
        &self,
        _call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, loom_core::LoomError> {
        if let Some(action) = &self.after {
            if let ToolResultAction::Replace(replacement) = action {
                *result = replacement.clone();
            }
            return Ok(action.clone());
        }
        Ok(ToolResultAction::Continue)
    }
}

struct MarkerMiddleware {
    runs: Arc<Mutex<usize>>,
}

#[async_trait]
impl Middleware for MarkerMiddleware {
    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        *self.runs.lock().unwrap() += 1;
        next(call).await
    }
}

fn toolkit_with_hidden() -> (Arc<Toolkit>, RecordedCalls) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let hidden: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "hidden_probe",
        exposure: ToolExposure::Hidden,
        calls: calls.clone(),
    });
    let toolkit =
        Toolkit::new_with_origins(vec![(hidden, ToolOrigin::extension("demo"))], Vec::new());
    (Arc::new(toolkit), calls)
}

#[test]
fn nested_execution_runs_hidden_tools_with_origin_metadata_and_depth() {
    let (toolkit, calls) = toolkit_with_hidden();
    let payloads = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordHook {
        payloads: payloads.clone(),
        after: None,
    }));
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let agent = Agent::builder(provider, "model")
        .toolkit((*toolkit).clone())
        .hooks(hooks)
        .build();

    assert_eq!(
        agent.tool_origin("hidden_probe"),
        Some(ToolOrigin::extension("demo"))
    );
    assert_eq!(agent.tool_origin("missing"), None);
    assert_eq!(toolkit.active_tools().len(), 0);

    let result = block_on(agent.execute_nested_tool(
        "hidden_probe",
        json!({"value": "7"}),
        Some("call-1".into()),
        2,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content.len(), 1);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, json!({"value": 7}));
    assert_eq!(calls[0].1, 2);
    let payloads = payloads.lock().unwrap();
    assert_eq!(payloads[0].call_id, "call-1");
    assert_eq!(payloads[0].origin, Some(ToolOrigin::extension("demo")));
    assert_eq!(payloads[0].namespace.as_deref(), Some("probe"));
    assert_eq!(payloads[0].exposure, ToolExposure::Hidden);
    assert!(payloads[0].annotations.read_only_hint);
}

#[test]
fn nested_execution_uses_middleware_policy_and_returns_errors_as_results() {
    let (toolkit, _) = toolkit_with_hidden();
    let runs = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let agent = Agent::builder(provider, "model")
        .toolkit((*toolkit).clone())
        .permission_policy(Arc::new(DenyPolicy))
        .middleware(Arc::new(MarkerMiddleware { runs: runs.clone() }))
        .build();

    let ok = block_on(agent.execute_nested_tool(
        "hidden_probe",
        json!({"value": 1}),
        None,
        0,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(!ok.is_error);
    assert_eq!(*runs.lock().unwrap(), 1);

    let denied =
        block_on(agent.execute_nested_tool("denied", json!({}), None, 0, CancellationToken::new()))
            .unwrap();
    assert!(denied.is_error);
    assert_eq!(
        denied.error.as_ref().map(|error| error.kind),
        Some(ErrorKind::InvalidRequest)
    );

    let unknown = block_on(agent.execute_nested_tool(
        "missing",
        json!({}),
        None,
        0,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(unknown.is_error);
    assert_eq!(
        unknown.error.map(|error| error.kind),
        Some(ErrorKind::InvalidRequest)
    );
}

#[test]
fn nested_execution_permission_denial_and_cancellation() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let denied: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "denied",
        exposure: ToolExposure::Direct,
        calls: calls.clone(),
    });
    let toolkit = Toolkit::new_with_origins(vec![(denied, ToolOrigin::Builtin)], Vec::new());
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let agent = Agent::builder(provider, "model")
        .toolkit(toolkit)
        .permission_policy(Arc::new(DenyPolicy))
        .build();
    let result = block_on(agent.execute_nested_tool(
        "denied",
        json!({"value": 1}),
        None,
        0,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(result.is_error);
    assert_eq!(
        result.error.map(|error| error.kind),
        Some(ErrorKind::Permission)
    );
    assert!(calls.lock().unwrap().is_empty());

    let token = CancellationToken::new();
    let wait: Arc<dyn Tool> = Arc::new(DeadlineTool {
        cancel: token.clone(),
    });
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let agent = Agent::builder(provider, "model").tool(wait).build();
    let error =
        block_on(agent.execute_nested_tool("wait", json!({}), None, 1, token.clone())).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
}

#[test]
fn nested_execution_after_hook_block_replaces_result() {
    let (toolkit, _) = toolkit_with_hidden();
    let payloads = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(RecordHook {
        payloads,
        after: Some(ToolResultAction::Block("nope".into())),
    }));
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let agent = Agent::builder(provider, "model")
        .toolkit((*toolkit).clone())
        .hooks(hooks)
        .build();
    let result = block_on(agent.execute_nested_tool(
        "hidden_probe",
        json!({"value": 2}),
        None,
        0,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(result.is_error);
    assert_eq!(
        result.error.as_ref().map(|error| error.kind),
        Some(ErrorKind::Permission)
    );
}
