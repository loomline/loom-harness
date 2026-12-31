use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use loom_core::agent::Agent;
use loom_core::cancellation::CancellationToken;
use loom_core::error::ErrorKind;
use loom_core::event::ModelEvent;
use loom_core::message::{ContentBlock, Message, Role, ToolResult};
use loom_core::tool::{Tool, ToolContext};
use loom_core::toolkit::{ToolGroup, Toolkit};
use loom_testing::ScriptedProvider;

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct Answer {
    answer: i32,
}

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn message_contains(message: &Message, needle: &str) -> bool {
    message.content.iter().any(|block| match block {
        ContentBlock::Text { text } => text.contains(needle),
        _ => false,
    })
}

struct DummyTool {
    name: &'static str,
    description: &'static str,
}

#[async_trait]
impl Tool for DummyTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct UserFinalAnswerTool {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Tool for UserFinalAnswerTool {
    fn name(&self) -> &str {
        "final_answer"
    }

    fn description(&self) -> &str {
        "User tool that happens to use the reserved name"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ToolResult::text("user final_answer")
    }
}

#[test]
fn native_text_json_returns_value_and_sets_schema() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "{\"answer\": 42}",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 42 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let schema = requests[0]
        .params
        .response_schema
        .as_ref()
        .expect("request carries response schema");
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["answer"]["type"], "integer");

    let final_answer = requests[0]
        .tools
        .iter()
        .find(|tool| tool.name == "final_answer")
        .expect("final_answer tool attached");
    assert_eq!(&final_answer.parameters, schema);
    assert_eq!(provider.remaining_responses(), 0);
}

#[test]
fn fallback_tool_call_returns_value_without_extra_model_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call_1",
            "final_answer",
            json!({"answer": 7}),
        )]),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 7 });
    assert_eq!(provider.remaining_responses(), 0);
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn invalid_response_retries_with_schema_feedback() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("not json"),
        text_response("{\"answer\": 3}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 3 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let feedback = "Your previous answer did not match the required JSON schema";
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| { message.role == Role::User && message_contains(message, feedback) })
    );
}

#[test]
fn text_retry_preserves_original_user_input_once_before_feedback() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("not json"),
        text_response("{\"answer\": 3}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 3 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    let original = Message::user("give me an answer");
    assert_eq!(messages.first(), Some(&original));
    assert_eq!(
        messages
            .iter()
            .filter(|message| **message == original)
            .count(),
        1
    );
    let assistant = messages
        .iter()
        .position(|message| message.role == Role::Assistant)
        .expect("assistant reply in retry request");
    let feedback = messages
        .iter()
        .position(|message| {
            message.role == Role::User
                && message_contains(
                    message,
                    "Your previous answer did not match the required JSON schema",
                )
        })
        .expect("schema feedback in retry request");
    assert!(assistant < feedback);
    assert_eq!(feedback, messages.len() - 1);
}

#[test]
fn tool_retry_keeps_original_input_and_tool_results_in_order() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call_1", "lookup", json!({})),
        ]))],
        text_response("not json"),
        text_response("{\"answer\": 3}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(DummyTool {
            name: "lookup",
            description: "look up a value",
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 3 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let messages = &requests[2].messages;
    let original = Message::user("give me an answer");
    assert_eq!(messages.first(), Some(&original));
    assert_eq!(
        messages
            .iter()
            .filter(|message| **message == original)
            .count(),
        1
    );
    assert_eq!(messages[1].role, Role::Assistant);
    assert!(matches!(
        messages[1].content.first(),
        Some(ContentBlock::ToolCall { id, name, .. }) if id == "call_1" && name == "lookup"
    ));
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(
        messages[2].content,
        vec![ContentBlock::tool_result(
            "call_1",
            Some("lookup".to_string()),
            vec![ContentBlock::text("ok")],
            false,
        )]
    );
    assert_eq!(messages[3].role, Role::Assistant);
    assert!(message_contains(&messages[3], "not json"));
    assert_eq!(messages[4].role, Role::User);
    assert!(message_contains(
        &messages[4],
        "Your previous answer did not match the required JSON schema"
    ));
    assert_eq!(messages.len(), 5);
}

#[test]
fn validation_retries_are_exhausted_after_three_attempts() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("not json"),
        text_response("not json"),
        text_response("not json"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let error = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("validation"));
    assert_eq!(provider.requests().len(), 3);
}

#[test]
fn invalid_leading_fence_falls_back_to_embedded_json() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "```text\nnot json\n```\n{\"answer\": 5}",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 5 });
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn prose_with_fenced_json_array_is_parsed() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "Here you go:\n```json\n[1, 2, 3]\n```\nDone.",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Vec<i32> = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me a list",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, vec![1, 2, 3]);
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn fenced_json_code_block_is_accepted() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "```json\n{\"answer\": 5}\n```",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 5 });
}

#[test]
fn agent_with_toolkit_keeps_tools_active_groups_and_final_answer() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "{\"answer\": 1}",
    )]));
    let toolkit = Toolkit::new(
        vec![
            Arc::new(DummyTool {
                name: "always",
                description: "always available",
            }),
            Arc::new(DummyTool {
                name: "gated",
                description: "grouped tool",
            }),
        ],
        vec![ToolGroup::new("files", "file access", ["gated"], false)],
    );
    toolkit.activate_group("files").unwrap();
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit)
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 1 });

    let names: Vec<String> = provider.requests()[0]
        .tools
        .iter()
        .map(|definition| definition.name.clone())
        .collect();
    assert!(names.iter().any(|name| name == "final_answer"));
    assert!(names.iter().any(|name| name == "always"));
    assert!(names.iter().any(|name| name == "gated"));
}

#[test]
fn invalid_final_answer_retry_includes_tool_result_for_the_failed_call() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(
                "call_final_bad",
                "final_answer",
                json!({"answer": 999999999999i64}),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call_final_good", "final_answer", json!({"answer": 7})),
        ]))],
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 7 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    let assistant_pos = messages
        .iter()
        .position(|message| {
            message.role == Role::Assistant
                && message.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolCall { id, .. } if id == "call_final_bad")
                })
        })
        .expect("failed final_answer assistant message in retry request");
    assert_eq!(messages[assistant_pos + 1].role, Role::Tool);
    assert!(matches!(
        messages[assistant_pos + 1].content.first(),
        Some(ContentBlock::ToolResult {
            tool_call_id,
            ..
        }) if tool_call_id == "call_final_bad"
    ));
    assert_eq!(messages.last().unwrap().role, Role::User);
    assert!(message_contains(
        messages.last().unwrap(),
        "Your previous answer did not match the required JSON schema"
    ));
}

#[derive(Debug, JsonSchema, PartialEq)]
struct StrictAnswer {
    answer: i32,
}

impl<'de> Deserialize<'de> for StrictAnswer {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let answer = match value.get("answer").and_then(Value::as_i64) {
            Some(answer)
                if answer != 0 && (i32::MIN as i64..=i32::MAX as i64).contains(&answer) =>
            {
                answer as i32
            }
            _ => {
                return Err(serde::de::Error::custom("answer must be a non-zero i32"));
            }
        };
        Ok(StrictAnswer { answer })
    }
}

#[test]
fn final_answer_interrupt_keeps_sibling_tool_calls_paired_on_retry() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call_final", "final_answer", json!({"answer": 0})),
            ContentBlock::tool_call("call_lookup", "lookup", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call_good", "final_answer", json!({"answer": 7})),
        ]))],
    ]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(DummyTool {
            name: "lookup",
            description: "look up a value",
        }))
        .build();

    let answer: StrictAnswer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, StrictAnswer { answer: 7 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    let assistant_pos = messages
        .iter()
        .position(|message| {
            message.role == Role::Assistant
                && message.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolCall { id, .. } if id == "call_final")
                })
        })
        .expect("assistant message with interrupted final_answer");
    let mut result_ids = Vec::new();
    for message in &messages[assistant_pos + 1..] {
        if message.role != Role::Tool {
            break;
        }
        for block in &message.content {
            if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                result_ids.push(tool_call_id.clone());
            }
        }
    }
    assert!(
        result_ids.contains(&"call_final".to_string())
            && result_ids.contains(&"call_lookup".to_string()),
        "every tool call in the interrupted assistant message needs a result, got {result_ids:?}"
    );
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
struct BoundedAnswer {
    #[schemars(length(min = 1))]
    name: String,
    #[schemars(range(min = 1.0, max = 100.0))]
    score: f64,
}

#[test]
fn text_fallback_validates_schema_only_constraints() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("{\"name\":\"\",\"score\":200}"),
        text_response("{\"name\":\"ok\",\"score\":50}"),
    ]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: BoundedAnswer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(
        answer,
        BoundedAnswer {
            name: "ok".into(),
            score: 50.0
        }
    );
    assert_eq!(
        provider.requests().len(),
        2,
        "text answer violating schema-only constraints must be retried"
    );
}

#[test]
fn cancelled_token_before_start_returns_cancelled_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let agent = Agent::builder(provider.clone(), "test-model").build();
    let cancel = CancellationToken::new();
    cancel.cancel();

    let error = block_on(loom_structured::run_structured::<Answer>(
        &agent,
        vec![],
        "give me an answer",
        cancel,
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(provider.requests().is_empty());
}

#[test]
fn user_tool_named_final_answer_is_replaced_by_structured_output_tool() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call_1",
            "final_answer",
            json!({"answer": 9}),
        )]),
    )]]));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let agent = Agent::builder(provider.clone(), "test-model")
        .tool(Arc::new(UserFinalAnswerTool {
            calls: calls.clone(),
        }))
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 9 });
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let requests = provider.requests();
    let final_tools: Vec<_> = requests[0]
        .tools
        .iter()
        .filter(|tool| tool.name == "final_answer")
        .collect();
    assert_eq!(final_tools.len(), 1, "{:?}", requests[0].tools);
    assert_eq!(
        final_tools[0].description,
        "Call this tool with the final structured answer matching the required JSON schema. Pass the answer as the tool arguments; do not answer in plain text."
    );
}

#[test]
fn toolkit_user_tool_named_final_answer_is_replaced_by_structured_output_tool() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call_1",
            "final_answer",
            json!({"answer": 11}),
        )]),
    )]]));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let toolkit = Toolkit::new(
        vec![
            Arc::new(UserFinalAnswerTool {
                calls: calls.clone(),
            }),
            Arc::new(DummyTool {
                name: "helper",
                description: "Helper tool",
            }),
        ],
        Vec::new(),
    );
    let agent = Agent::builder(provider.clone(), "test-model")
        .toolkit(toolkit)
        .build();

    let answer: Answer = block_on(loom_structured::run_structured(
        &agent,
        vec![],
        "give me an answer",
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 11 });
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let requests = provider.requests();
    assert_eq!(
        requests[0]
            .tools
            .iter()
            .filter(|tool| tool.name == "final_answer")
            .count(),
        1
    );
    assert!(requests[0].tools.iter().any(|tool| tool.name == "helper"));
}

#[test]
fn final_answer_fires_terminal_hooks_without_extra_model_turn() {
    use loom_core::event::AgentEndReason;
    use loom_core::hooks::{Hook, HookEvent};
    use std::sync::Mutex;

    struct RecordingHook {
        events: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Hook for RecordingHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), loom_core::LoomError> {
            let label = match event {
                HookEvent::ToolCallEnd { tool_name, .. } => format!("tool_end:{tool_name}"),
                HookEvent::TurnEnd { turn } => format!("turn_end:{turn}"),
                HookEvent::AgentEnd { reason } => format!("agent_end:{reason:?}"),
                _ => return Ok(()),
            };
            self.events.lock().unwrap().push(label);
            Ok(())
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call_final",
            "final_answer",
            json!({"answer": 99}),
        )]),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .hook(Arc::new(RecordingHook {
            events: events.clone(),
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
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "tool_end:final_answer".to_string(),
            "turn_end:1".to_string(),
            format!("agent_end:{:?}", AgentEndReason::Completed),
        ]
    );
}

#[test]
fn structured_options_native_sets_response_schema_without_final_answer_tool() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "{\"answer\": 42}",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured_with_options(
        &agent,
        vec![],
        "give me an answer",
        loom_structured::StructuredOptions::new(loom_structured::StructuredOutputSupport::Native),
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 42 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].params.response_schema.is_some(),
        "Native mode must set params.response_schema"
    );
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "final_answer"),
        "Native mode must NOT attach final_answer tool"
    );
}

#[test]
fn structured_options_tool_attaches_final_answer_without_response_schema() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call_tool_only",
            "final_answer",
            json!({"answer": 19}),
        )]),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured_with_options(
        &agent,
        vec![],
        "give me an answer",
        loom_structured::StructuredOptions::new(loom_structured::StructuredOutputSupport::Tool),
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 19 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].params.response_schema.is_none(),
        "Tool mode must NOT set params.response_schema"
    );
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "final_answer"),
        "Tool mode must attach final_answer tool"
    );
}

#[test]
fn structured_options_none_uses_prompt_guided_json_only() {
    let provider = Arc::new(ScriptedProvider::new(vec![text_response(
        "{\"answer\": 88}",
    )]));
    let agent = Agent::builder(provider.clone(), "test-model").build();

    let answer: Answer = block_on(loom_structured::run_structured_with_options(
        &agent,
        vec![],
        "give me an answer",
        loom_structured::StructuredOptions::new(loom_structured::StructuredOutputSupport::None),
        CancellationToken::new(),
    ))
    .unwrap();
    assert_eq!(answer, Answer { answer: 88 });

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].params.response_schema.is_none(),
        "None mode must NOT set params.response_schema"
    );
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "final_answer"),
        "None mode must NOT attach final_answer tool"
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|m| m.role == Role::User && message_contains(m, "JSON schema")),
        "None mode must include prompt-guided JSON schema instructions"
    );
}
