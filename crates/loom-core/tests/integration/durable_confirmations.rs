//! Regression tests for durable `SuspensionRequest::ConfirmationRequired`
//! preflight aggregation and `model.request` `Verdict::Ask` handling.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, EffectCommitPort,
    ErrorKind, ExecutionMode, ExecutionRef, Hook, LoomError, MergedBatchEffects, Message,
    ModelEvent, ModelRequest, OperationCommitPort, OperationIntentRecord, OperationOutcomeRecord,
    OperationOutcomeStatus, PermissionDecision, PermissionPolicy, PermissionRequest,
    ReadonlyContext, SuspensionRequest, Tool, ToolContext, ToolResult, Verdict,
    canonical_arguments_digest,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

struct NamedTool {
    name: &'static str,
    mode: ExecutionMode,
}

#[async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "test tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("ran {}: {}", self.name, args))
    }
}

struct AskForToolsPolicy {
    ask_tools: &'static [&'static str],
    reason: String,
}

impl PermissionPolicy for AskForToolsPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        if self.ask_tools.contains(&request.tool_name.as_str()) {
            PermissionDecision::ask(self.reason.clone())
        } else {
            PermissionDecision::allow()
        }
    }
}

#[derive(Default)]
struct RecordingPorts {
    intents: Mutex<Vec<OperationIntentRecord>>,
    outcomes: Mutex<Vec<OperationOutcomeRecord>>,
    effects: Mutex<Vec<(ExecutionRef, MergedBatchEffects)>>,
}

#[async_trait]
impl OperationCommitPort for RecordingPorts {
    async fn commit_intents(&self, intents: Vec<OperationIntentRecord>) -> Result<(), LoomError> {
        self.intents.lock().unwrap().extend(intents);
        Ok(())
    }

    async fn commit_outcome(&self, outcome: OperationOutcomeRecord) -> Result<(), LoomError> {
        self.outcomes.lock().unwrap().push(outcome);
        Ok(())
    }
}

#[async_trait]
impl EffectCommitPort for RecordingPorts {
    async fn commit_effects(
        &self,
        execution: ExecutionRef,
        effects: MergedBatchEffects,
    ) -> Result<(), LoomError> {
        self.effects.lock().unwrap().push((execution, effects));
        Ok(())
    }
}

struct ModelAskHook {
    reason: String,
}

#[async_trait]
impl Hook for ModelAskHook {
    async fn before_provider_request(
        &self,
        _ctx: &ReadonlyContext,
        _req: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        Ok(Verdict::Ask {
            reason: self.reason.clone(),
        })
    }
}

#[test]
fn parallel_batch_aggregates_all_preflight_confirmation_suspensions_atomically() {
    futures::executor::block_on(async {
        let args_1 = json!({ "cmd": "deploy prod" });
        let args_2 = json!({ "path": "README.md" });
        let args_3 = json!({ "cmd": "rotate keys" });
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant(vec![
                ContentBlock::tool_call("c1", "ask_a", args_1.clone()),
                ContentBlock::tool_call("c2", "allow_b", args_2.clone()),
                ContentBlock::tool_call("c3", "ask_c", args_3.clone()),
            ]),
        )]]));
        let ports = Arc::new(RecordingPorts::default());
        let secret = "sk-proj-supersecretvalue1234567890";
        let agent = Agent::builder(provider, "test-model")
            .tool(Arc::new(NamedTool {
                name: "ask_a",
                mode: ExecutionMode::Parallel,
            }))
            .tool(Arc::new(NamedTool {
                name: "allow_b",
                mode: ExecutionMode::Parallel,
            }))
            .tool(Arc::new(NamedTool {
                name: "ask_c",
                mode: ExecutionMode::Parallel,
            }))
            .permission_policy(Arc::new(AskForToolsPolicy {
                ask_tools: &["ask_a", "ask_c"],
                reason: format!("confirm call with token {secret}"),
            }))
            .durable_confirmations(true)
            .operation_commit_port(ports.clone())
            .effect_commit_port(ports.clone())
            .build();

        let (mut run, _steer) = agent.start(vec![], "go", CancellationToken::new()).unwrap();
        let mut end_reason = None;
        let mut tool_results_msg = None;
        while let Some(event) = run.next().await {
            match event {
                AgentEvent::AgentEnd { reason } => end_reason = Some(reason),
                AgentEvent::MessageEnd { message } if message.role == loom_core::Role::Tool => {
                    tool_results_msg = Some(message);
                }
                _ => {}
            }
        }

        assert_eq!(end_reason, Some(AgentEndReason::Suspended));

        // Only the allowed sibling produced a tool result; both Ask calls suspended.
        let tool_msg = tool_results_msg.expect("allowed sibling tool result");
        assert_eq!(tool_msg.content.len(), 1);
        assert!(matches!(
            &tool_msg.content[0],
            ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == "c2"
        ));

        // Intents committed in source order for all three admitted/suspended calls.
        let intents = ports.intents.lock().unwrap();
        let intent_ids: Vec<&str> = intents.iter().map(|i| i.tool_call_id.as_str()).collect();
        assert_eq!(intent_ids, vec!["c1", "c2", "c3"]);

        // Outcomes mark both Ask calls as Interrupted with no tool result.
        let outcomes = ports.outcomes.lock().unwrap();
        let interrupted: Vec<&str> = outcomes
            .iter()
            .filter(|o| {
                matches!(
                    o.status,
                    OperationOutcomeStatus::Interrupted {
                        outcome_unknown: false
                    }
                ) && o.result.is_none()
            })
            .map(|o| o.tool_call_id.as_str())
            .collect();
        assert_eq!(interrupted.len(), 2);
        assert!(interrupted.contains(&"c1"));
        assert!(interrupted.contains(&"c3"));

        // One atomic effect commit aggregates BOTH ConfirmationRequired records in source order.
        let effects = ports.effects.lock().unwrap();
        assert_eq!(effects.len(), 1);
        let suspensions = &effects[0].1.suspensions;
        assert_eq!(suspensions.len(), 2);
        match &suspensions[0] {
            SuspensionRequest::ConfirmationRequired {
                header,
                tool_name,
                reason,
                ..
            } => {
                assert_eq!(header.tool_call_id, "c1");
                assert_eq!(tool_name, "ask_a");
                assert_eq!(header.attempt, 1);
                assert_eq!(
                    header.argument_digest.as_deref(),
                    Some(canonical_arguments_digest(&args_1).as_str())
                );
                assert!(
                    !reason.contains(secret),
                    "secret leaked in reason: {reason}"
                );
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }
        match &suspensions[1] {
            SuspensionRequest::ConfirmationRequired {
                header,
                tool_name,
                reason,
                ..
            } => {
                assert_eq!(header.tool_call_id, "c3");
                assert_eq!(tool_name, "ask_c");
                assert_eq!(header.attempt, 1);
                assert_eq!(
                    header.argument_digest.as_deref(),
                    Some(canonical_arguments_digest(&args_3).as_str())
                );
                assert!(
                    !reason.contains(secret),
                    "secret leaked in reason: {reason}"
                );
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }
    });
}

#[test]
fn model_request_ask_suspends_when_durable_and_fails_closed_otherwise() {
    futures::executor::block_on(async {
        let secret = "sk-proj-modelsecret1234567890abcd";
        let provider_durable = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("never called"),
        )]]));
        let ports = Arc::new(RecordingPorts::default());
        let agent_durable = Agent::builder(provider_durable.clone(), "test-model")
            .hook(Arc::new(ModelAskHook {
                reason: format!("need approval {secret}"),
            }))
            .durable_confirmations(true)
            .effect_commit_port(ports.clone())
            .build();

        let (mut run, _steer) = agent_durable
            .start(vec![], "hi", CancellationToken::new())
            .unwrap();
        let mut end_reason = None;
        while let Some(event) = run.next().await {
            if let AgentEvent::AgentEnd { reason } = event {
                end_reason = Some(reason);
            }
        }
        assert_eq!(end_reason, Some(AgentEndReason::Suspended));
        assert!(
            provider_durable.requests().is_empty(),
            "provider must not be invoked when model.request suspends"
        );
        {
            let effects = ports.effects.lock().unwrap();
            assert_eq!(effects.len(), 1);
            assert_eq!(effects[0].1.suspensions.len(), 1);
            match &effects[0].1.suspensions[0] {
                SuspensionRequest::ConfirmationRequired {
                    header,
                    tool_name,
                    reason,
                    ..
                } => {
                    assert_eq!(tool_name, "model.request");
                    assert!(
                        header
                            .argument_digest
                            .as_deref()
                            .is_some_and(|d| !d.is_empty())
                    );
                    assert!(
                        !reason.contains(secret),
                        "secret leaked in reason: {reason}"
                    );
                }
                other => panic!("expected ConfirmationRequired, got {other:?}"),
            }
        }

        // Without durable confirmations and without a broker, model.request Ask fails closed.
        let provider_closed = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("never called"),
        )]]));
        let agent_closed = Agent::builder(provider_closed.clone(), "test-model")
            .hook(Arc::new(ModelAskHook {
                reason: "needs review".to_string(),
            }))
            .build();
        let (mut run, _steer) = agent_closed
            .start(vec![], "hi", CancellationToken::new())
            .unwrap();
        let mut end_reason = None;
        let mut seen_error_kind = None;
        while let Some(event) = run.next().await {
            match event {
                AgentEvent::Error { error } => seen_error_kind = Some(error.kind),
                AgentEvent::AgentEnd { reason } => end_reason = Some(reason),
                _ => {}
            }
        }
        assert_eq!(end_reason, Some(AgentEndReason::Error));
        assert_eq!(seen_error_kind, Some(ErrorKind::Permission));
        assert!(provider_closed.requests().is_empty());
    });
}
