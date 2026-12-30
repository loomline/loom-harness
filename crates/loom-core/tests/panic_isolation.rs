use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::LoomError;
use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, ErrorPhase};
use loom_core::event::{AgentEndReason, AgentEvent, ModelEvent};
use loom_core::hooks::{Hook, ToolCallContext, ToolCallPayload, ToolResultAction, Verdict};
use loom_core::message::{AgentInput, ContentBlock, Message, ToolResult};
use loom_core::middleware::{Middleware, MiddlewareContext, Next};
use loom_core::provider::{ModelProvider, ModelRequest, ModelStream};
use loom_core::tool::{ExecutionMode, Tool, ToolContext};
use loom_testing::ScriptedProvider;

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

fn errors(events: &[AgentEvent]) -> Vec<&LoomError> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Error { error } => Some(error),
            _ => None,
        })
        .collect()
}

struct PanickingTool;

#[async_trait]
impl Tool for PanickingTool {
    fn name(&self) -> &str {
        "panic_tool"
    }

    fn description(&self) -> &str {
        "always panics"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        panic!("boom in tool");
    }
}

struct NormalTool;

#[async_trait]
impl Tool for NormalTool {
    fn name(&self) -> &str {
        "normal"
    }

    fn description(&self) -> &str {
        "returns ok"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct RecordingAfterHook {
    after_calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.after_calls
            .lock()
            .unwrap()
            .push(call.tool_name.clone());
        Ok(ToolResultAction::Continue)
    }
}

#[test]
fn tool_panic_becomes_error_result_and_loop_continues() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "panic_tool", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let after_calls = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(PanickingTool))
        .hook(Arc::new(RecordingAfterHook {
            after_calls: after_calls.clone(),
        }))
        .build();

    let events = run_all(&agent, "go");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 2);

    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } if tool_call_id == "c1" => Some((result, is_error)),
            _ => None,
        })
        .expect("tool execution end");
    assert!(*end.1);
    assert!(end.0.is_error);
    let error = end.0.error.as_ref().expect("panic error attached");
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.phase, Some(ErrorPhase::Tool));
    assert_eq!(error.message, "tool panicked: boom in tool");
    assert!(!error.retryable);
    assert_eq!(
        end.0.content,
        vec![ContentBlock::text("tool panicked: boom in tool")]
    );

    // The panicked call never reaches after_tool_call hooks.
    assert!(after_calls.lock().unwrap().is_empty());
    // The agent loop emitted no fatal AgentEvent::Error for the tool panic.
    assert!(errors(&events).is_empty());
    // The tool result is what the model sees on the next turn.
    let second = &provider.requests()[1];
    let tool_result = second
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find(|block| matches!(block, ContentBlock::ToolResult { .. }))
        .expect("tool result in transcript");
    match tool_result {
        ContentBlock::ToolResult {
            is_error, content, ..
        } => {
            assert!(is_error);
            assert_eq!(
                content,
                &vec![ContentBlock::text("tool panicked: boom in tool")]
            );
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

struct PanicInputHook;

#[async_trait]
impl Hook for PanicInputHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        panic!("input hook boom");
    }
}

struct PanicModelHook;

#[async_trait]
impl Hook for PanicModelHook {
    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        panic!("model hook boom");
    }
}

#[test]
fn hook_panic_in_transform_input_ends_run_with_hook_phase_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(PanicInputHook))
        .build();
    let events = run_all(&agent, "hi");
    assert!(provider.requests().is_empty());
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::Internal);
    assert_eq!(errors[0].phase, Some(ErrorPhase::Hook));
    assert_eq!(errors[0].message, "hook panicked: input hook boom");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

#[test]
fn hook_panic_in_before_provider_request_yields_single_error_before_turn_start() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(PanicModelHook))
        .build();
    let events = run_all(&agent, "hi");
    assert!(provider.requests().is_empty());
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::Internal);
    assert_eq!(errors[0].phase, Some(ErrorPhase::Hook));
    assert_eq!(errors[0].message, "hook panicked: model hook boom");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnStart { .. }))
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

struct SyncPanicProvider;

impl ModelProvider for SyncPanicProvider {
    fn name(&self) -> &str {
        "sync-panic"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        panic!("provider setup boom");
    }
}

struct PollPanicProvider;

impl ModelProvider for PollPanicProvider {
    fn name(&self) -> &str {
        "poll-panic"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        futures::stream::once(async {
            panic!("provider stream boom");
            #[allow(unreachable_code)]
            ModelEvent::Message(Message::assistant_text("unreachable"))
        })
        .boxed()
    }
}

#[test]
fn provider_sync_panic_yields_stream_phase_error() {
    let agent = Agent::builder(Arc::new(SyncPanicProvider), "m").build();
    let events = run_all(&agent, "hi");
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::Internal);
    assert_eq!(errors[0].phase, Some(ErrorPhase::Stream));
    assert_eq!(
        errors[0].message,
        "model provider panicked: provider setup boom"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

#[test]
fn provider_stream_poll_panic_yields_stream_phase_error() {
    let agent = Agent::builder(Arc::new(PollPanicProvider), "m").build();
    let events = run_all(&agent, "hi");
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::Internal);
    assert_eq!(errors[0].phase, Some(ErrorPhase::Stream));
    assert_eq!(
        errors[0].message,
        "model provider panicked: provider stream boom"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

struct PanicModelMiddleware;

#[async_trait]
impl Middleware for PanicModelMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        _request: ModelRequest,
        _next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        panic!("middleware boom");
    }
}

#[test]
fn middleware_panic_yields_middleware_phase_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(PanicModelMiddleware))
        .build();
    let events = run_all(&agent, "hi");
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ErrorKind::Internal);
    assert_eq!(errors[0].phase, Some(ErrorPhase::Middleware));
    assert_eq!(errors[0].message, "middleware panicked: middleware boom");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

struct PanicToolMiddleware;

#[async_trait]
impl Middleware for PanicToolMiddleware {
    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        _call: ToolCallContext,
        _next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        panic!("tool mw boom");
    }
}

#[test]
fn tool_middleware_panic_becomes_tool_error_result() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "normal", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(NormalTool))
        .middleware(Arc::new(PanicToolMiddleware))
        .build();
    let events = run_all(&agent, "go");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                ..
            } if tool_call_id == "c1" => Some(result),
            _ => None,
        })
        .expect("tool execution end");
    assert!(end.is_error);
    let error = end.error.as_ref().expect("error attached");
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.phase, Some(ErrorPhase::Tool));
    assert_eq!(error.message, "tool panicked: tool mw boom");
    assert!(errors(&events).is_empty());
}
