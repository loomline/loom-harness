use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::ErrorKind;
use loom_core::hooks::ToolCallContext;
use loom_core::hooks::{Hook, HookRegistry, ToolCallPayload, ToolGate, ToolResultAction};
use loom_core::message::ToolResult;
use loom_core::middleware::{Middleware, MiddlewareContext, Next};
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
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, loom_core::LoomError> {
        self.payloads.lock().unwrap().push(call.clone());
        Ok(ToolGate::Allow)
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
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
    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        *self.runs.lock().unwrap() += 1;
        next.call(call).await.unwrap()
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
        after: Some(ToolResultAction::Block {
            reason: "nope".into(),
        }),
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

struct DisableLoadoutHook {
    disabled: &'static str,
}

#[async_trait]
impl Hook for DisableLoadoutHook {
    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        loadout: &mut loom_core::ToolLoadout,
    ) -> Result<(), loom_core::LoomError> {
        loadout.disable(self.disabled);
        Ok(())
    }
}

struct NestedCallerTool {
    agent_slot: Arc<Mutex<Option<Agent>>>,
    target: &'static str,
}

#[async_trait]
impl Tool for NestedCallerTool {
    fn name(&self) -> &str {
        "caller"
    }

    fn description(&self) -> &str {
        "calls another tool nested during a live turn"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        let agent = self.agent_slot.lock().unwrap().clone().expect("agent set");
        match agent
            .execute_nested_tool(
                self.target,
                json!({"value": 1}),
                Some("live-nested".into()),
                ctx.nested_depth + 1,
                ctx.cancel,
            )
            .await
        {
            Ok(result) => result,
            Err(err) => ToolResult::error(err.message),
        }
    }
}

#[test]
fn nested_execution_enforces_loadout_ceiling_denied_and_hidden_rules() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let direct_allowed: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "allowed",
        exposure: ToolExposure::Direct,
        calls: calls.clone(),
    });
    let direct_blocked: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "blocked",
        exposure: ToolExposure::Direct,
        calls: calls.clone(),
    });
    let hidden_allowed: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "hidden_ok",
        exposure: ToolExposure::Hidden,
        calls: calls.clone(),
    });
    let hidden_denied: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "hidden_no",
        exposure: ToolExposure::Hidden,
        calls: calls.clone(),
    });
    let base = Toolkit::new(
        vec![
            direct_allowed,
            direct_blocked,
            hidden_allowed,
            hidden_denied,
        ],
        Vec::new(),
    );
    let mut loadout = base.loadout();
    loadout.allow_only(["allowed"]);
    loadout.disable("hidden_no");
    let overlaid = base.apply_loadout(loadout);

    let agent = Agent::builder(Arc::new(ScriptedProvider::new(Vec::new())), "model")
        .toolkit(overlaid)
        .build();

    let ok = block_on(agent.execute_nested_tool(
        "allowed",
        json!({"value": 1}),
        None,
        1,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(!ok.is_error, "{ok:?}");

    let hidden_ok = block_on(agent.execute_nested_tool(
        "hidden_ok",
        json!({"value": 2}),
        None,
        1,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(!hidden_ok.is_error, "{hidden_ok:?}");

    let out_of_ceiling = block_on(agent.execute_nested_tool(
        "blocked",
        json!({"value": 3}),
        None,
        1,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(out_of_ceiling.is_error);
    assert_eq!(
        out_of_ceiling.error.as_ref().map(|e| e.kind),
        Some(ErrorKind::InvalidRequest)
    );

    let denied_hidden = block_on(agent.execute_nested_tool(
        "hidden_no",
        json!({"value": 4}),
        None,
        1,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(denied_hidden.is_error);
    assert_eq!(
        denied_hidden.error.as_ref().map(|e| e.kind),
        Some(ErrorKind::InvalidRequest)
    );
}

#[test]
fn nested_execution_sees_active_turn_loadout_during_live_turn() {
    use futures::StreamExt;
    use loom_core::{AgentEvent, ContentBlock, Message, ModelEvent, StopReason};

    let calls = Arc::new(Mutex::new(Vec::new()));
    let agent_slot = Arc::new(Mutex::new(None));
    let caller: Arc<dyn Tool> = Arc::new(NestedCallerTool {
        agent_slot: agent_slot.clone(),
        target: "forbidden",
    });
    let forbidden: Arc<dyn Tool> = Arc::new(ProbeTool {
        name: "forbidden",
        exposure: ToolExposure::Direct,
        calls: calls.clone(),
    });
    let toolkit = Toolkit::new(vec![caller, forbidden], Vec::new());

    let mut call_msg = Message::assistant(vec![ContentBlock::ToolCall {
        id: "call-1".into(),
        name: "caller".into(),
        arguments: json!({}),
        arguments_error: None,
    }]);
    call_msg.stop_reason = Some(StopReason::ToolUse);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(call_msg)],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(DisableLoadoutHook {
        disabled: "forbidden",
    }));

    let agent = Agent::builder(provider, "model")
        .toolkit(toolkit)
        .hooks(hooks)
        .build();
    *agent_slot.lock().unwrap() = Some(agent.clone());

    let events: Vec<AgentEvent> = block_on(async {
        let (handle, _steer) = agent
            .start(Vec::new(), "go", CancellationToken::new())
            .unwrap();
        handle.collect().await
    });
    assert!(
        calls.lock().unwrap().is_empty(),
        "forbidden tool must not run"
    );
    let saw_unknown = events.iter().any(|ev| match ev {
        AgentEvent::ToolExecutionEnd { result, .. } => {
            result.is_error
                && result
                    .error
                    .as_ref()
                    .is_some_and(|e| e.kind == ErrorKind::InvalidRequest)
        }
        _ => false,
    });
    assert!(
        saw_unknown,
        "expected unknown/denied nested tool error: {events:?}"
    );

    // After the turn ends, the active turn toolkit guard must be cleared.
    let after = block_on(agent.execute_nested_tool(
        "forbidden",
        json!({"value": 9}),
        None,
        1,
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(!after.is_error, "{after:?}");
}
