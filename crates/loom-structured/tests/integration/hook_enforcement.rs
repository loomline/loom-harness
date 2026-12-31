use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::executor::block_on;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::event::{AgentEndReason, ModelEvent};
use loom_core::hooks::{
    Hook, HookEvent, HookRegistration, HookRegistry, ToolCallContext, ToolCallPayload, ToolGate,
    ToolResultAction,
};
use loom_core::message::{ContentBlock, Message, Role, ToolResult};
use loom_core::middleware::{Middleware, MiddlewareContext, Next};
use loom_core::tool::{Tool, ToolContext};
use loom_testing::ScriptedProvider;

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Answer {
    answer: i32,
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn final_answer_call(id: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, "final_answer", args),
    ]))]
}

fn has_error_tool_result_containing(messages: &[Message], call_id: &str, needle: &str) -> bool {
    messages.iter().any(|message| {
        message.role == Role::Tool
            && message.content.iter().any(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } if tool_call_id == call_id && *is_error => content.iter().any(
                    |inner| matches!(inner, ContentBlock::Text { text } if text.contains(needle)),
                ),
                _ => false,
            })
    })
}

struct BlockAnswerHook {
    blocked_value: i64,
    reason: &'static str,
}

#[async_trait]
impl Hook for BlockAnswerHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if call.tool_name == "final_answer"
            && call.arguments.get("answer").and_then(Value::as_i64) == Some(self.blocked_value)
        {
            return Ok(ToolResultAction::Block {
                reason: self.reason.to_string(),
            });
        }
        Ok(ToolResultAction::Continue)
    }
}

#[test]
fn after_tool_call_block_rejects_final_answer_and_does_not_leak_stale_args() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_blocked", json!({"answer": 7})),
        text_response("unable to comply"),
        text_response("still unable"),
        text_response("cannot answer"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(BlockAnswerHook {
            blocked_value: 7,
            reason: "policy denied",
        }))
        .build();

    let err = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        has_error_tool_result_containing(&requests[1].messages, "call_blocked", "policy denied"),
        "blocked final_answer must surface as an error tool result to the model"
    );
}

#[test]
fn after_tool_call_block_on_first_call_allows_later_unblocked_final_answer() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_blocked", json!({"answer": 7})),
        final_answer_call("call_allowed", json!({"answer": 42})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(BlockAnswerHook {
            blocked_value: 7,
            reason: "value 7 forbidden",
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 42 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(has_error_tool_result_containing(
        &requests[1].messages,
        "call_blocked",
        "value 7 forbidden"
    ));
}

#[test]
fn after_tool_call_error_rejects_final_answer() {
    struct ErrorOnSevenHook;

    #[async_trait]
    impl Hook for ErrorOnSevenHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer"
                && call.arguments.get("answer").and_then(Value::as_i64) == Some(7)
            {
                return Err(LoomError::tool("after-hook exploded"));
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_err", json!({"answer": 7})),
        text_response("failed"),
        text_response("failed"),
        text_response("failed"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(ErrorOnSevenHook))
        .build();

    let err = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(has_error_tool_result_containing(
        &requests[1].messages,
        "call_err",
        "after-hook exploded"
    ));
}

#[test]
fn after_tool_call_replace_or_mutate_to_error_rejects_final_answer() {
    struct RejectByErrorMutationHook;

    #[async_trait]
    impl Hook for RejectByErrorMutationHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            match call.arguments.get("answer").and_then(Value::as_i64) {
                Some(7) => Ok(ToolResultAction::Replace(
                    ToolResult::error("replaced with error")
                        .with_structured_output(json!({"answer": 7})),
                )),
                Some(8) => {
                    result.is_error = true;
                    result.content = vec![ContentBlock::text("mutated to error")];
                    Ok(ToolResultAction::Continue)
                }
                _ => Ok(ToolResultAction::Continue),
            }
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_replace_err", json!({"answer": 7})),
        final_answer_call("call_mutate_err", json!({"answer": 8})),
        text_response("no valid answer"),
        text_response("no valid answer"),
        text_response("no valid answer"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(RejectByErrorMutationHook))
        .build();

    let err = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    assert!(has_error_tool_result_containing(
        &requests[1].messages,
        "call_replace_err",
        "replaced with error"
    ));
    assert!(has_error_tool_result_containing(
        &requests[2].messages,
        "call_mutate_err",
        "mutated to error"
    ));
}

#[test]
fn after_tool_call_replace_with_valid_structured_output_is_honored() {
    struct RewriteStructuredHook {
        saw_original_structured: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Hook for RewriteStructuredHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" {
                if result.structured_output() == Some(&json!({"answer": 7})) {
                    self.saw_original_structured.store(true, Ordering::SeqCst);
                }
                return Ok(ToolResultAction::Replace(ToolResult::structured(
                    "sanitized",
                    json!({"answer": 42}),
                )));
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let saw_original = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![final_answer_call(
        "call_1",
        json!({"answer": 7}),
    )]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(RewriteStructuredHook {
            saw_original_structured: saw_original.clone(),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert!(
        saw_original.load(Ordering::SeqCst),
        "after_tool_call should observe the initial structured_output from final_answer"
    );
    assert_eq!(answer, Answer { answer: 42 });
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn after_tool_call_replace_with_invalid_structured_output_triggers_retry() {
    struct RewriteInvalidOnceHook {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for RewriteInvalidOnceHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(ToolResultAction::Replace(ToolResult::structured(
                    "corrupted",
                    json!({"answer": "not-an-integer"}),
                )));
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_1", json!({"answer": 7})),
        final_answer_call("call_2", json!({"answer": 99})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(RewriteInvalidOnceHook {
            calls: AtomicUsize::new(0),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 99 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn after_tool_call_replace_with_json_text_is_honored() {
    struct RewriteTextJsonHook;

    #[async_trait]
    impl Hook for RewriteTextJsonHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" {
                return Ok(ToolResultAction::Replace(ToolResult::text(
                    "{\"answer\": 55}",
                )));
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![final_answer_call(
        "call_1",
        json!({"answer": 7}),
    )]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(RewriteTextJsonHook))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 55 });
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn after_tool_call_replace_with_redacted_text_does_not_leak_pre_hook_args() {
    struct RedactFirstAnswerHook {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for RedactFirstAnswerHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(ToolResultAction::Replace(ToolResult::text("[REDACTED]")));
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_1", json!({"answer": 7})),
        final_answer_call("call_2", json!({"answer": 12})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(RedactFirstAnswerHook {
            calls: AtomicUsize::new(0),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 12 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn after_tool_call_in_place_content_edit_preserves_structured_output() {
    struct AnnotateContentHook;

    #[async_trait]
    impl Hook for AnnotateContentHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" {
                result.content = vec![ContentBlock::text("audited confirmation")];
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![final_answer_call(
        "call_1",
        json!({"answer": 19}),
    )]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(AnnotateContentHook))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 19 });
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn blocked_final_answer_followed_by_invalid_final_answer_does_not_reuse_blocked_args() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call_blocked", "final_answer", json!({"answer": 7})),
            ContentBlock::tool_call("call_invalid", "final_answer", json!({"answer": "bad"})),
        ]))],
        text_response("{\"answer\": 21}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(BlockAnswerHook {
            blocked_value: 7,
            reason: "blocked first call",
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 21 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn before_tool_call_deny_and_rewrite_are_respected_on_final_answer() {
    struct GateFinalAnswerHook;

    #[async_trait]
    impl Hook for GateFinalAnswerHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            if call.tool_name != "final_answer" {
                return Ok(ToolGate::Allow);
            }
            match call.arguments.get("answer").and_then(Value::as_i64) {
                Some(7) => Ok(ToolGate::DenyToModel {
                    reason: "7 is disallowed".to_string(),
                }),
                Some(33) => Ok(ToolGate::Rewrite {
                    arguments: json!({"answer": 44}),
                }),
                _ => Ok(ToolGate::Allow),
            }
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_denied", json!({"answer": 7})),
        final_answer_call("call_rewritten", json!({"answer": 33})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(GateFinalAnswerHook))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 44 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn tool_middleware_error_after_execute_rejects_final_answer() {
    struct PostErrorMiddleware {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Middleware for PostErrorMiddleware {
        async fn tool_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            call: ToolCallContext,
            next: Next<ToolCallContext, ToolResult>,
        ) -> ToolResult {
            let result = next.call(call).await.unwrap();
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return ToolResult::error("middleware post-execution failure");
            }
            result
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_mw_err", json!({"answer": 7})),
        final_answer_call("call_mw_ok", json!({"answer": 88})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .middleware(Arc::new(PostErrorMiddleware {
            calls: AtomicUsize::new(0),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 88 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn after_tool_call_panic_rejects_final_answer() {
    struct PanicFirstHook {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for PanicFirstHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("after_tool_call boom");
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_panic", json!({"answer": 7})),
        final_answer_call("call_ok", json!({"answer": 66})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(PanicFirstHook {
            calls: AtomicUsize::new(0),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 66 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn cancellation_during_after_tool_call_returns_cancelled() {
    struct CancelInAfterHook {
        cancel: CancellationToken,
    }

    #[async_trait]
    impl Hook for CancelInAfterHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            self.cancel.cancel();
            Ok(ToolResultAction::Continue)
        }
    }

    let cancel = CancellationToken::new();
    let provider = Arc::new(ScriptedProvider::new(vec![final_answer_call(
        "call_cancel",
        json!({"answer": 7}),
    )]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(CancelInAfterHook {
            cancel: cancel.clone(),
        }))
        .build();

    let err = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        cancel,
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Cancelled);
}

#[test]
fn before_tool_call_redirect_away_from_final_answer_does_not_accept_other_tool() {
    struct OtherStructuredTool;

    #[async_trait]
    impl Tool for OtherStructuredTool {
        fn name(&self) -> &str {
            "other_tool"
        }

        fn description(&self) -> &str {
            "Returns a structured payload matching Answer"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::structured("other", json!({"answer": 999}))
        }
    }

    struct RedirectFirstCallHook {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for RedirectFirstCallHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            if call.tool_name == "final_answer" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                call.tool_name = "other_tool".to_string();
                call.arguments = json!({});
            }
            Ok(ToolGate::Allow)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_redirected", json!({"answer": 7})),
        final_answer_call("call_real", json!({"answer": 25})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(OtherStructuredTool))
        .hook(Arc::new(RedirectFirstCallHook {
            calls: AtomicUsize::new(0),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 25 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn after_tool_call_timeout_rejects_final_answer() {
    struct SlowFirstAfterHook {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for SlowFirstAfterHook {
        async fn after_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &ToolCallPayload,
            _result: &mut ToolResult,
        ) -> Result<ToolResultAction, LoomError> {
            if call.tool_name == "final_answer" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                std::future::pending::<()>().await;
            }
            Ok(ToolResultAction::Continue)
        }
    }

    let mut hooks = HookRegistry::new();
    hooks.add_with_registration(
        Arc::new(SlowFirstAfterHook {
            calls: AtomicUsize::new(0),
        }),
        HookRegistration::new("slow-after").with_timeout(Duration::from_millis(20)),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        final_answer_call("call_timeout", json!({"answer": 7})),
        final_answer_call("call_ok", json!({"answer": 31})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hooks(hooks)
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 31 });
    assert_eq!(provider.requests().len(), 2);
    assert!(has_error_tool_result_containing(
        &provider.requests()[1].messages,
        "call_timeout",
        "timed out"
    ));
}

#[test]
fn final_answer_followed_by_sibling_suspension_returns_error() {
    struct SuspendingTool;

    #[async_trait]
    impl Tool for SuspendingTool {
        fn name(&self) -> &str {
            "pause_tool"
        }

        fn description(&self) -> &str {
            "Suspends execution awaiting user input"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
            ctx.request_user_input(loom_core::UserInputPrompt::new("susp-1", "confirm?"))
                .expect("suspension recorded");
            ToolResult::text("suspended")
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("call_final", "final_answer", json!({"answer": 7})),
            ContentBlock::tool_call("call_pause", "pause_tool", json!({})),
        ]),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(SuspendingTool))
        .build();

    let err = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Internal);
    assert!(err.message.contains("suspended"), "got: {}", err.message);
}

#[test]
fn blocked_final_answer_companion_json_not_harvested_after_textless_final_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("{\"answer\": 7}"),
            ContentBlock::tool_call("call_blocked", "final_answer", json!({"answer": 7})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::thinking("cannot answer after block"),
            ContentBlock::text("   "),
        ]))],
        text_response("{\"answer\": 42}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(BlockAnswerHook {
            blocked_value: 7,
            reason: "policy denied",
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 42 });
    assert_eq!(provider.requests().len(), 3);
}

#[test]
fn blocked_final_answer_companion_json_not_harvested_on_end_invocation() {
    struct EndInvocationTool;

    #[async_trait]
    impl Tool for EndInvocationTool {
        fn name(&self) -> &str {
            "end_tool"
        }

        fn description(&self) -> &str {
            "Ends the current invocation after execution"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
            ctx.request_end_invocation();
            ToolResult::text("ended")
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("{\"answer\": 7}"),
            ContentBlock::tool_call("call_blocked", "final_answer", json!({"answer": 7})),
            ContentBlock::tool_call("call_end", "end_tool", json!({})),
        ]))],
        final_answer_call("call_ok", json!({"answer": 55})),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(EndInvocationTool))
        .hook(Arc::new(BlockAnswerHook {
            blocked_value: 7,
            reason: "policy denied",
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 55 });
    assert_eq!(provider.requests().len(), 2);
}

#[test]
fn run_structured_drains_stream_so_run_settled_hook_fires() {
    struct SettledHook {
        settled: Arc<std::sync::Mutex<Vec<AgentEndReason>>>,
    }

    #[async_trait]
    impl Hook for SettledHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if let HookEvent::RunSettled { reason } = event {
                self.settled.lock().unwrap().push(reason.clone());
            }
            Ok(())
        }
    }

    let settled = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![final_answer_call(
        "call_ok",
        json!({"answer": 17}),
    )]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(SettledHook {
            settled: settled.clone(),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 17 });
    assert_eq!(*settled.lock().unwrap(), vec![AgentEndReason::Completed]);
}
