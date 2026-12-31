use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEvent, ContentBlock, ErrorKind, FailureOrigin, Hook, HookRegistry, LoomError,
    Message, ModelEvent, OperationCommitPort, OperationIntentRecord, OperationOutcomeRecord,
    OperationOutcomeStatus, PermissionBroker, PermissionDecision, PermissionMode,
    PermissionRequest, SideEffectState, StopReason, Tool, ToolCallPayload, ToolContext, ToolGate,
    ToolResult,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

struct ReadOnlyTool {
    name: &'static str,
}

#[async_trait]
impl Tool for ReadOnlyTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "read only probe"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct MutatingTool {
    name: &'static str,
    called: Arc<Mutex<bool>>,
}

#[async_trait]
impl Tool for MutatingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "mutating probe"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn is_read_only(&self) -> bool {
        false
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        *self.called.lock().unwrap() = true;
        ToolResult::text("mutated")
    }
}

struct GateHook {
    gate: ToolGate,
    seen_read_only: Arc<Mutex<Vec<(String, bool)>>>,
}

#[async_trait]
impl Hook for GateHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.seen_read_only
            .lock()
            .unwrap()
            .push((call.tool_name.clone(), call.read_only));
        Ok(self.gate.clone())
    }
}

struct NamedGateHook {
    label: &'static str,
    gate: ToolGate,
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Hook for NamedGateHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.order.lock().unwrap().push(self.label);
        Ok(self.gate.clone())
    }
}

struct FixedBroker(PermissionDecision);

#[async_trait]
impl PermissionBroker for FixedBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        self.0.clone()
    }
}

struct RecordingCommitPort {
    outcomes: Arc<Mutex<Vec<OperationOutcomeRecord>>>,
}

#[async_trait]
impl OperationCommitPort for RecordingCommitPort {
    async fn commit_intents(&self, _intents: Vec<OperationIntentRecord>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn commit_outcome(&self, outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
        self.outcomes.lock().unwrap().push(outcome);
        Ok(())
    }
}

fn tool_call_msg(id: &str, name: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: loom_core::Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, json!({}))],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    })]
}

#[test]
fn unavailable_tool_gate_populates_read_only_and_converts_without_panicking() {
    futures::executor::block_on(async {
        let called = Arc::new(Mutex::new(false));
        let seen_read_only = Arc::new(Mutex::new(Vec::new()));
        let outcomes = Arc::new(Mutex::new(Vec::new()));

        let mut hooks = HookRegistry::new();
        hooks.add(Arc::new(GateHook {
            gate: ToolGate::Unavailable {
                state: "restricted_mode".to_string(),
                reason: "writes disabled".to_string(),
            },
            seen_read_only: Arc::clone(&seen_read_only),
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            tool_call_msg("c1", "write_item"),
            vec![ModelEvent::Message(Message::assistant_text("done"))],
        ]));

        let agent = Agent::builder(provider, "m")
            .tool(Arc::new(ReadOnlyTool { name: "read_item" }))
            .tool(Arc::new(MutatingTool {
                name: "write_item",
                called: Arc::clone(&called),
            }))
            .hooks(hooks)
            .operation_commit_port(Arc::new(RecordingCommitPort {
                outcomes: Arc::clone(&outcomes),
            }))
            .build();

        let (mut stream, _steer) = agent
            .start(vec![], "go", loom_core::CancellationToken::new())
            .unwrap();
        let mut tool_result = None;
        while let Some(ev) = stream.next().await {
            if let AgentEvent::ToolExecutionEnd { result, .. } = ev {
                tool_result = Some(result);
            }
        }

        assert!(!*called.lock().unwrap());
        assert_eq!(
            *seen_read_only.lock().unwrap(),
            vec![("write_item".to_string(), false)]
        );

        let result = tool_result.expect("tool result emitted");
        assert!(result.is_error);
        let err = result.error.expect("structured error");
        assert_eq!(err.kind, ErrorKind::ToolUnavailable);
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("tool_unavailable_in_state")
        );
        let failure = result.failure.expect("tool failure");
        assert_eq!(failure.origin, FailureOrigin::Harness);
        assert_eq!(failure.side_effect, SideEffectState::NotStarted);
        assert_eq!(failure.code.as_deref(), Some("tool_unavailable_in_state"));
        assert!(
            failure.hint.as_deref().is_some_and(|h| !h.is_empty()),
            "expected actionable hint: {failure:?}"
        );
        assert_eq!(
            outcomes.lock().unwrap()[0].status,
            OperationOutcomeStatus::Denied
        );
    });
}

#[test]
fn earlier_ask_gate_does_not_mask_later_deny_unavailable_or_abort() {
    futures::executor::block_on(async {
        for stronger in [
            ToolGate::DenyToModel {
                reason: "blocked".to_string(),
            },
            ToolGate::Unavailable {
                state: "locked".to_string(),
                reason: "paused".to_string(),
            },
            ToolGate::AbortRun {
                reason: "loop abort".to_string(),
            },
        ] {
            let order = Arc::new(Mutex::new(Vec::new()));
            let mut hooks = HookRegistry::new();
            hooks.add(Arc::new(NamedGateHook {
                label: "ask",
                gate: ToolGate::Ask {
                    reason: "confirm".to_string(),
                },
                order: Arc::clone(&order),
            }));
            hooks.add(Arc::new(NamedGateHook {
                label: "stronger",
                gate: stronger.clone(),
                order: Arc::clone(&order),
            }));
            let mut payload = ToolCallPayload {
                call_id: "c1".to_string(),
                tool_name: "probe".to_string(),
                arguments: json!({}),
                cancel: loom_core::CancellationToken::new(),
                spec: loom_core::ToolSpec {
                    name: "probe".to_string(),
                    description: String::new(),
                    parameters: json!({ "type": "object" }),
                    timeout: None,
                    execution_mode: loom_core::ExecutionMode::Parallel,
                    exposure: loom_core::ToolExposure::Direct,
                    namespace: None,
                    default_active: true,
                    annotations: loom_core::ToolAnnotations::default(),
                    result_compactability: loom_core::ResultCompactability::Default,
                },
                origin: None,
                namespace: None,
                exposure: loom_core::ToolExposure::Direct,
                annotations: loom_core::ToolAnnotations::default(),
                read_only: false,
            };
            let decided = hooks
                .before_tool_call(&loom_core::ReadonlyContext::default(), &mut payload)
                .await
                .unwrap();
            assert_eq!(decided, stronger);
            assert_eq!(*order.lock().unwrap(), vec!["ask", "stronger"]);
        }
    });
}

#[test]
fn permission_broker_distinguishes_user_rejected_and_approval_timeout() {
    futures::executor::block_on(async {
        for (decision, expected_kind, expected_origin) in [
            (
                PermissionDecision::user_rejected("nope"),
                ErrorKind::UserRejected,
                FailureOrigin::User,
            ),
            (
                PermissionDecision::timed_out("deadline elapsed"),
                ErrorKind::ApprovalTimeout,
                FailureOrigin::Harness,
            ),
        ] {
            let called = Arc::new(Mutex::new(false));
            let outcomes = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(ScriptedProvider::new(vec![
                tool_call_msg("c1", "write_item"),
                vec![ModelEvent::Message(Message::assistant_text("done"))],
            ]));
            let agent = Agent::builder(provider, "m")
                .permission_mode(PermissionMode::default())
                .permission_policy(Arc::new(AskAllPolicy))
                .permission_broker(Arc::new(FixedBroker(decision)))
                .tool(Arc::new(MutatingTool {
                    name: "write_item",
                    called: Arc::clone(&called),
                }))
                .operation_commit_port(Arc::new(RecordingCommitPort {
                    outcomes: Arc::clone(&outcomes),
                }))
                .build();

            let (mut stream, _steer) = agent
                .start(vec![], "go", loom_core::CancellationToken::new())
                .unwrap();
            let mut tool_result = None;
            while let Some(ev) = stream.next().await {
                if let AgentEvent::ToolExecutionEnd { result, .. } = ev {
                    tool_result = Some(result);
                }
            }
            assert!(!*called.lock().unwrap());
            let result = tool_result.expect("tool result");
            let failure = result.failure.expect("failure");
            assert_eq!(failure.kind, expected_kind);
            assert_eq!(failure.origin, expected_origin);
            assert_eq!(failure.side_effect, SideEffectState::NotStarted);
            assert_eq!(
                outcomes.lock().unwrap()[0].status,
                OperationOutcomeStatus::Denied
            );
        }
    });
}

struct AskAllPolicy;

impl loom_core::PermissionPolicy for AskAllPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::ask("need approval")
    }
}
