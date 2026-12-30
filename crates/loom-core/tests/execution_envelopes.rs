use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use loom_core::execution::{
    ExecutionControl, ExecutionFrame, ExecutionRef, ExecutionTrigger, InvocationContext,
    InvocationIdentity, MemoryStateAccessor, NoopExecutionServices, OperationKind, ReadonlyContext,
    SuspensionResolutionEntry, ToolResumeContext, TraceContext,
};
use loom_core::projector::{ProjectionInput, RequestProjector};
use loom_core::{
    Agent, AgentEvent, AgentInput, CancellationToken, ContentBlock, Hook, InteractionResolution,
    LoomError, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream, PromptSection,
    RetryConfig, RetryMiddleware, Tool, ToolContext, ToolResult, ToolSpec,
};

struct RecordingProvider {
    turns: Mutex<Vec<Vec<ModelEvent>>>,
}

impl RecordingProvider {
    fn new(turns: Vec<Vec<ModelEvent>>) -> Self {
        Self {
            turns: Mutex::new(turns),
        }
    }
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        "recording"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        let mut turns = self.turns.lock().unwrap();
        let events = if turns.is_empty() {
            vec![ModelEvent::Message(Message::assistant_text("done"))]
        } else {
            turns.remove(0)
        };
        Box::pin(futures::stream::iter(events))
    }
}

struct SimpleTool(&'static str);

#[async_trait]
impl Tool for SimpleTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "simple test tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.to_string(),
            description: "simple test tool".to_string(),
            parameters: json!({"type": "object"}),
            timeout: None,
            execution_mode: Default::default(),
            annotations: Default::default(),
            result_compactability: Default::default(),
            exposure: Default::default(),
            namespace: None,
            default_active: true,
        }
    }

    async fn execute(&self, _arguments: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

type CapturedCtx = Arc<Mutex<Vec<(ExecutionRef, ExecutionFrame, Option<String>)>>>;

struct CaptureProjector(CapturedCtx);

impl RequestProjector for CaptureProjector {
    fn project(
        &self,
        ctx: &ReadonlyContext,
        input: &ProjectionInput<'_>,
    ) -> Result<Vec<Message>, LoomError> {
        self.0.lock().unwrap().push((
            ctx.execution(),
            ctx.frame().clone(),
            ctx.trace().traceparent.clone(),
        ));
        Ok(input.messages.to_vec())
    }
}

struct CaptureHook {
    seen_turn_ctx: CapturedCtx,
    seen_cancel_live: Arc<Mutex<Option<bool>>>,
}

#[async_trait]
impl Hook for CaptureHook {
    async fn on_system_prompt(
        &self,
        ctx: &ReadonlyContext,
        _sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        self.seen_turn_ctx.lock().unwrap().push((
            ctx.execution(),
            ctx.frame().clone(),
            ctx.trace().traceparent.clone(),
        ));
        *self.seen_cancel_live.lock().unwrap() = Some(!ctx.cancel().is_cancelled());
        Ok(())
    }
}

#[test]
fn run_handle_envelopes_preserve_retry_attempt_resumed_tool_and_readonly_ctx() {
    futures::executor::block_on(async {
        let proj_seen = Arc::new(Mutex::new(Vec::new()));
        let hook_seen = Arc::new(Mutex::new(Vec::new()));
        let cancel_ok = Arc::new(Mutex::new(None));
        let cancel = CancellationToken::new();
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let mut control = ExecutionControl::new(cancel.clone());
        control.trace = TraceContext::new().with_traceparent(tp).unwrap();
        let inv = InvocationContext::new(
            InvocationIdentity::root(
                "sess-env",
                "agent-env",
                "inv-env",
                ExecutionTrigger::UserInput,
            ),
            control,
            Arc::new(NoopExecutionServices),
            Arc::new(MemoryStateAccessor::new()),
            AgentInput::default(),
        );
        let provider = RecordingProvider::new(vec![
            vec![ModelEvent::Error(
                LoomError::provider("transient").with_retryable(true),
            )],
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::tool_call("call-r", "resumable", json!({})),
            ]))],
            vec![ModelEvent::Message(Message::assistant_text("done"))],
        ]);
        let retry = RetryConfig::new(1, Duration::from_millis(1), Duration::from_millis(10))
            .with_jitter(false);
        let agent = Agent::builder(Arc::new(provider), "m")
            .tool(Arc::new(SimpleTool("resumable")))
            .projector(Arc::new(CaptureProjector(Arc::clone(&proj_seen))))
            .hook(Arc::new(CaptureHook {
                seen_turn_ctx: Arc::clone(&hook_seen),
                seen_cancel_live: Arc::clone(&cancel_ok),
            }))
            .middleware(Arc::new(RetryMiddleware::new(retry)))
            .invocation_context(inv)
            .build();

        let mut resumes = HashMap::new();
        resumes.insert(
            "call-r".to_string(),
            ToolResumeContext {
                suspension_id: "ix-r".to_string(),
                attempt: 4,
                resolutions: vec![SuspensionResolutionEntry {
                    interaction_id: "ix-r".to_string(),
                    resolution: InteractionResolution::approved(),
                }],
                checkpoint: None,
            },
        );
        let (mut run, _) = agent
            .start_with_resume(vec![], "go", resumes, cancel)
            .expect("start_with_resume");

        let mut envelopes = Vec::new();
        while let Some(env) = run.next_envelope().await {
            envelopes.push(env);
        }

        let proj_calls = proj_seen.lock().unwrap().clone();
        assert_eq!(proj_calls.len(), 2);
        let (p_exec, p_frame, p_tp) = &proj_calls[0];
        assert_eq!(p_exec.session_id, "sess-env");
        assert_eq!(p_exec.invocation_id, "inv-env");
        assert_eq!(
            p_frame,
            &ExecutionFrame::ModelAttempt {
                model_call_id: "inv-env-model-1".to_string(),
                attempt: 1,
            }
        );
        assert_eq!(p_tp.as_deref(), Some(tp));
        assert_eq!(
            proj_calls[1].1,
            ExecutionFrame::ModelAttempt {
                model_call_id: "inv-env-model-2".to_string(),
                attempt: 1,
            }
        );

        let hook_calls = hook_seen.lock().unwrap().clone();
        assert_eq!(hook_calls.len(), 2);
        let (h_exec, h_frame, h_tp) = &hook_calls[0];
        assert_eq!(h_exec.session_id, "sess-env");
        assert_eq!(h_frame, &ExecutionFrame::Step { index: 1 });
        assert_eq!(h_tp.as_deref(), Some(tp));
        assert_eq!(hook_calls[1].1, ExecutionFrame::Step { index: 2 });
        assert_eq!(*cancel_ok.lock().unwrap(), Some(true));

        let retry_env = envelopes
            .iter()
            .find(|e| matches!(e.event, AgentEvent::RetryStart { attempt: 1, .. }))
            .expect("RetryStart envelope");
        assert_eq!(
            retry_env.frame,
            ExecutionFrame::ModelAttempt {
                model_call_id: "inv-env-model-1".to_string(),
                attempt: 2,
            }
        );

        let tool_env = envelopes
            .iter()
            .find(|e| {
                matches!(
                    &e.event,
                    AgentEvent::ToolExecutionEnd { tool_call_id, .. } if tool_call_id == "call-r"
                )
            })
            .expect("ToolExecutionEnd envelope");
        assert_eq!(tool_env.execution.session_id, "sess-env");
        assert_eq!(tool_env.execution.invocation_id, "inv-env");
        assert!(
            tool_env
                .execution
                .operation_id
                .as_deref()
                .is_some_and(|s| s.starts_with("inv-env-op-")),
            "expected authoritative operation_id, got {:?}",
            tool_env.execution.operation_id
        );
        assert_eq!(
            tool_env.frame,
            ExecutionFrame::Operation {
                kind: OperationKind::Tool,
                attempt: 4,
            }
        );
    });
}
