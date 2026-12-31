use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use loom_core::agent::Agent;
use loom_core::error::LoomError;
use loom_core::event::{AgentEndReason, AgentEvent, ModelEvent};
use loom_core::hooks::{
    ContextTransform, Hook, ToolCallPayload, ToolGate, ToolResultAction, Verdict,
};
use loom_core::message::{AgentInput, ContentBlock, Message, Role, ToolResult};
use loom_core::provider::ModelRequest;
use loom_testing::ScriptedProvider;

use super::helpers::{EchoTool, blocks_text, message_text, result_text, run_all, tags};

// ---------------------------------------------------------------------------
// 9. Hooks
// ---------------------------------------------------------------------------

struct RecordingHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("transform_input:{}", input_text(input)));
        if let Some(ContentBlock::Text { text }) = input.content.first_mut() {
            text.push_str("-ti");
        }
        Ok(())
    }

    async fn transform_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("transform_context".into());
        for message in context.messages.iter_mut() {
            if message.role == Role::User {
                for block in &mut message.content {
                    if let ContentBlock::Text { text } = block
                        && !text.ends_with("-ctx")
                    {
                        text.push_str("-ctx");
                    }
                }
                break;
            }
        }
        Ok(())
    }

    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before_provider_request:{}", request.model));
        request.params.temperature = Some(0.5);
        Ok(Verdict::Continue)
    }

    async fn after_provider_response(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push("after_provider_response".into());
        if let Some(ContentBlock::Text { text }) = message.content.first_mut() {
            text.push_str("-hook");
        }
        Ok(())
    }

    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before_tool_call:{}", call.tool_name));
        if call.tool_name == "denied" {
            return Ok(ToolGate::DenyToModel {
                reason: "policy".into(),
            });
        }
        if call.tool_name == "echo" {
            call.arguments = json!({"value": 99});
        }
        Ok(ToolGate::Allow)
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("after_tool_call:{}", call.tool_name));
        if call.tool_name == "echo" {
            result.content = vec![ContentBlock::text("rewritten-result")];
        }
        Ok(ToolResultAction::Continue)
    }
}

#[test]
fn hooks_are_invoked_and_can_mutate_lifecycle_data() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let echo_received = Arc::new(Mutex::new(Vec::new()));
    let denied_received = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("working"),
            ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
            ContentBlock::tool_call("c2", "denied", json!({"value": 2})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("final"))],
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(EchoTool::new("echo", echo_received.clone())))
        .tool(Arc::new(EchoTool::new("denied", denied_received.clone())))
        .hook(Arc::new(RecordingHook { log: log.clone() }))
        .build();

    let events = run_all(&agent, vec![], "hi");

    // transform_input modified the user message.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(message_text(&requests[0].messages[0]), "hi-ti-ctx");

    // before_provider_request saw the request and changed params.
    assert_eq!(requests[0].params.temperature, Some(0.5));
    assert_eq!(requests[1].params.temperature, Some(0.5));

    // before_tool_call rewrote echo's args; tool saw the rewritten args.
    assert_eq!(
        echo_received.lock().unwrap().as_slice(),
        &[json!({"value": 99})]
    );
    // Start event still carries the original model arguments.
    let start = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                arguments,
                ..
            } if tool_call_id == "c1" => Some(arguments.clone()),
            _ => None,
        })
        .expect("start for c1");
    assert_eq!(start, json!({"value": 1}));

    // Denied tool never executed.
    assert!(denied_received.lock().unwrap().is_empty());
    let denied_end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } if tool_call_id == "c2" => Some((result.clone(), *is_error)),
            _ => None,
        })
        .expect("end for c2");
    assert!(denied_end.1);
    assert!(denied_end.0.is_error);
    assert!(result_text(&denied_end.0).contains("denied"));
    assert_eq!(result_text(&denied_end.0), "tool call denied: policy");

    // after_tool_call rewrote echo's result.
    let echo_end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } if tool_call_id == "c1" => Some((result.clone(), *is_error)),
            _ => None,
        })
        .expect("end for c1");
    assert!(!echo_end.1);
    assert_eq!(result_text(&echo_end.0), "rewritten-result");

    // after_provider_response mutated the assistant message before MessageEnd.
    let message_ends: Vec<&Message> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(message_ends.len(), 2);
    assert_eq!(message_text(message_ends[0]), "working-hook");
    assert_eq!(message_text(message_ends[1]), "final-hook");

    // Provider's second request carries the mutated assistant message and the
    // hook-rewritten / denied tool results.
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, Role::Tool);
    assert_eq!(tool_msg.content.len(), 2);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(!is_error);
            assert_eq!(blocks_text(content), "rewritten-result");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    match &tool_msg.content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c2");
            assert!(*is_error);
            assert_eq!(blocks_text(content), "tool call denied: policy");
        }
        other => panic!("expected tool result, got {other:?}"),
    }

    // Every hook method was invoked.
    let log = log.lock().unwrap().clone();
    for expected in [
        "transform_input:hi",
        "transform_context",
        "before_provider_request:test-model",
        "after_provider_response",
        "before_tool_call:echo",
        "before_tool_call:denied",
        "after_tool_call:echo",
    ] {
        assert!(
            log.iter().any(|entry| entry == expected),
            "missing hook call {expected} in {log:?}"
        );
    }
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

struct FailingInputHook;

#[async_trait]
impl Hook for FailingInputHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        Err(LoomError::config("bad input"))
    }
}

fn input_text(input: &AgentInput) -> String {
    input
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn transform_input_hook_error_ends_run_with_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingInputHook))
        .build();

    let events = run_all(&agent, vec![], "hi");

    assert_eq!(
        tags(&events),
        vec!["agent_start", "error", "agent_end:error"]
    );
    assert_eq!(
        events[1],
        AgentEvent::Error {
            error: LoomError::config("bad input")
        }
    );
    assert_eq!(
        events[2],
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        }
    );
    assert!(provider.requests().is_empty());
}

#[test]
fn stage_final_runs_after_stage_late_and_stage_default() {
    use loom_core::hooks::{HookRegistration, HookRegistry};

    const {
        assert!(HookRegistration::STAGE_FINAL > HookRegistration::STAGE_LATE);
        assert!(HookRegistration::STAGE_LATE > HookRegistration::STAGE_DEFAULT);
        assert!(HookRegistration::STAGE_DEFAULT > HookRegistration::STAGE_EARLY);
    }

    struct OrderHook {
        label: &'static str,
        log: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Hook for OrderHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            self.log.lock().unwrap().push(self.label);
            Ok(Verdict::Continue)
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = HookRegistry::new();
    // Register in reverse order to prove stage sorting places STAGE_FINAL last.
    for (name, stage) in [
        ("final", HookRegistration::STAGE_FINAL),
        ("late", HookRegistration::STAGE_LATE),
        ("default", HookRegistration::STAGE_DEFAULT),
        ("early", HookRegistration::STAGE_EARLY),
    ] {
        registry.register(
            Arc::new(OrderHook {
                label: name,
                log: Arc::clone(&log),
            }),
            HookRegistration::new(name).with_stage(stage),
        );
    }

    let mut request = ModelRequest::default();
    let verdict = futures::executor::block_on(
        registry.before_provider_request(&loom_core::ReadonlyContext::default(), &mut request),
    )
    .unwrap();
    assert_eq!(verdict, Verdict::Continue);
    assert_eq!(
        *log.lock().unwrap(),
        vec!["early", "default", "late", "final"]
    );
}
