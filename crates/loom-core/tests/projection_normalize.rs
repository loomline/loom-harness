use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    Hook, LoomError, Message, ModelEvent, Role, StopReason, Tool, ToolContext, ToolResult,
    normalize_request_messages,
};
use loom_testing::ScriptedProvider;

fn tool_result_text(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::ToolResult { content, .. } => Some(
            content
                .iter()
                .filter_map(|inner| match inner {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
        ),
        _ => None,
    }
}

struct RecordingTool {
    name: &'static str,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

#[async_trait]
impl Tool for RecordingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "recording tool"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.calls
            .lock()
            .unwrap()
            .push((ctx.call_id.clone(), args.clone()));
        ToolResult::text(format!("ok:{}", args["path"].as_str().unwrap_or("")))
    }
}

struct RecordingToolHooks {
    before: Arc<Mutex<Vec<String>>>,
    after: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingToolHooks {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut loom_core::ToolCallPayload,
    ) -> Result<loom_core::ToolGate, LoomError> {
        self.before.lock().unwrap().push(call.call_id.clone());
        Ok(loom_core::ToolGate::Allow)
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &loom_core::ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<loom_core::ToolResultAction, LoomError> {
        self.after.lock().unwrap().push(call.call_id.clone());
        Ok(loom_core::ToolResultAction::Continue)
    }
}

#[test]
fn strips_error_and_cancelled_assistant_turns_and_their_tool_results_without_mutating_context() {
    let mut err_msg = Message::assistant(vec![
        ContentBlock::Thinking {
            thinking: "partial thought".into(),
            signature: Some("   ".into()),
        },
        ContentBlock::tool_call("c_err", "read", json!({"path": "a"})),
    ]);
    err_msg.stop_reason = Some(StopReason::Error);

    let mut cancel_msg = Message::assistant(vec![
        ContentBlock::Thinking {
            thinking: "cancelled thought".into(),
            signature: Some("partial_sig".into()),
        },
        ContentBlock::tool_call("c_cancel", "read", json!({"path": "b"})),
    ]);
    cancel_msg.stop_reason = Some(StopReason::Cancelled);

    let context = vec![
        Message::user("start"),
        err_msg,
        Message::tool_results(vec![ContentBlock::tool_result(
            "c_err",
            Some("read".into()),
            vec![ContentBlock::text("err result")],
            true,
        )]),
        cancel_msg,
        Message::tool_results(vec![ContentBlock::tool_result(
            "c_cancel",
            Some("read".into()),
            vec![ContentBlock::text("cancel result")],
            true,
        )]),
        Message::user("continue"),
    ];
    let original_context = context.clone();

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("recovered"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m").build();
    let events = block_on(
        agent
            .start(context.clone(), "final", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    // Original history passed by caller is untouched.
    assert_eq!(context, original_context);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![
            Message::user("start"),
            Message::user("continue"),
            Message::user("final"),
        ]
    );
}

#[test]
fn repairs_unpaired_tool_calls_and_strips_orphans_duplicates_and_malformed_ids() {
    let mut messages = vec![
        Message::user("hi"),
        // Orphan result with no preceding assistant tool call.
        Message::tool_results(vec![ContentBlock::tool_result(
            "orphan",
            Some("read".into()),
            vec![ContentBlock::text("orphan output")],
            false,
        )]),
        // Assistant with only malformed tool calls is dropped entirely.
        Message::assistant(vec![
            ContentBlock::tool_call("", "read", json!({})),
            ContentBlock::tool_call("id_empty_name", "   ", json!({})),
        ]),
        // Completed assistant with two valid calls and one malformed call.
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({"path": "1"})),
            ContentBlock::tool_call("", "bad", json!({})),
            ContentBlock::tool_call("c2", "write", json!({"path": "2"})),
        ]),
        // Out-of-order result for c2, duplicate for c2, orphan for c999; c1 is missing.
        Message::tool_results(vec![
            ContentBlock::tool_result(
                "c2",
                Some("write".into()),
                vec![ContentBlock::text("wrote 2")],
                false,
            ),
            ContentBlock::tool_result(
                "c2",
                Some("write".into()),
                vec![ContentBlock::text("duplicate wrote 2")],
                false,
            ),
            ContentBlock::tool_result(
                "c999",
                Some("unknown".into()),
                vec![ContentBlock::text("orphan")],
                false,
            ),
        ]),
        Message::user("next"),
    ];

    normalize_request_messages(&mut messages);

    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0], Message::user("hi"));
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[1].content.len(), 2);

    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[2].content.len(), 2);
    match &messages[2].content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            tool_name,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert_eq!(tool_name.as_deref(), Some("read"));
            assert!(*is_error);
        }
        other => panic!("expected synthetic error result for c1, got {other:?}"),
    }
    assert!(
        tool_result_text(&messages[2].content[0])
            .unwrap()
            .contains("interrupted")
    );
    match &messages[2].content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c2");
            assert!(!*is_error);
        }
        other => panic!("expected real result for c2, got {other:?}"),
    }
    assert_eq!(
        tool_result_text(&messages[2].content[1]).unwrap(),
        "wrote 2"
    );
    assert_eq!(messages[3], Message::user("next"));
}

#[test]
fn empty_input_wake_turn_after_interrupted_assistant_does_not_end_with_assistant() {
    let mut cancelled = Message::assistant(vec![
        ContentBlock::Thinking {
            thinking: "halfway".into(),
            signature: Some("sig".into()),
        },
        ContentBlock::text("partial response"),
    ]);
    cancelled.stop_reason = Some(StopReason::Cancelled);

    let context = vec![Message::user("please help"), cancelled];
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m").build();

    let events = block_on(
        agent
            .start(context, AgentInput::default(), CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, vec![Message::user("please help")]);
    assert_ne!(
        requests[0].messages.last().map(|m| m.role),
        Some(Role::Assistant)
    );
}

#[test]
fn malformed_tool_call_fails_without_hooks_or_body_while_sibling_executes_and_recovers() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let before = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(Mutex::new(Vec::new()));

    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::malformed_tool_call(
                "call_bad",
                "read",
                "invalid tool arguments JSON: expected `,`",
            ),
            ContentBlock::tool_call("call_good", "read", json!({"path": "ok.txt"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));

    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(RecordingTool {
            name: "read",
            calls: calls.clone(),
        }))
        .hook(Arc::new(RecordingToolHooks {
            before: before.clone(),
            after: after.clone(),
        }))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    // Only the valid sibling call entered before_tool_call, execute, and after_tool_call.
    assert_eq!(*before.lock().unwrap(), vec!["call_good"]);
    assert_eq!(*after.lock().unwrap(), vec!["call_good"]);
    assert_eq!(
        *calls.lock().unwrap(),
        vec![("call_good".to_string(), json!({"path": "ok.txt"}))]
    );

    let bad_end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } if tool_call_id == "call_bad" => Some((result.clone(), *is_error)),
            _ => None,
        })
        .expect("ToolExecutionEnd for call_bad");
    assert!(bad_end.1);
    assert_eq!(bad_end.0.error_kind_of(), Some(ErrorKind::InvalidRequest));

    // Turn 2 received both tool results in source order and recovered cleanly.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let tool_msg = requests[1]
        .messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .expect("tool results message on turn 2");
    assert_eq!(tool_msg.content.len(), 2);
    assert!(
        tool_result_text(&tool_msg.content[0])
            .unwrap()
            .contains("invalid tool arguments JSON")
    );
    assert_eq!(tool_result_text(&tool_msg.content[1]).unwrap(), "ok:ok.txt");
}

#[test]
fn partial_assistant_drops_tool_call_with_empty_id_or_name_on_error() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::ToolCallArgsDelta {
            index: 0,
            delta: "{\"path\":\"a\"}".into(),
        },
        ModelEvent::Error(LoomError::provider("stream broke")),
    ]]));
    let agent = Agent::builder(provider, "m").build();

    let events = block_on(
        agent
            .start(vec![], "go", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    let end = events
        .iter()
        .rev()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("assistant message end");
    assert_eq!(end.stop_reason, Some(StopReason::Error));
    assert!(
        !end.content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolCall { .. })),
        "partial tool call without id/name must be omitted: {:?}",
        end.content
    );
}

#[test]
fn reused_call_id_on_later_interrupted_turn_preserves_earlier_completed_tool_result() {
    for stop_reason in [StopReason::Error, StopReason::Cancelled] {
        let mut completed = Message::assistant(vec![ContentBlock::tool_call(
            "call_1",
            "read",
            json!({"path": "ok.txt"}),
        )]);
        completed.stop_reason = Some(StopReason::ToolUse);

        let mut interrupted = Message::assistant(vec![ContentBlock::tool_call(
            "call_1",
            "read",
            json!({"path": "fail.txt"}),
        )]);
        interrupted.stop_reason = Some(stop_reason);

        let mut messages = vec![
            Message::user("first"),
            completed.clone(),
            Message::tool_results(vec![ContentBlock::tool_result(
                "call_1",
                Some("read".into()),
                vec![ContentBlock::text("real turn-1 result")],
                false,
            )]),
            interrupted,
            Message::tool_results(vec![ContentBlock::tool_result(
                "call_1",
                Some("read".into()),
                vec![ContentBlock::text("interrupted turn-2 result")],
                true,
            )]),
            Message::user("retry"),
        ];

        normalize_request_messages(&mut messages);

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0], Message::user("first"));
        assert_eq!(messages[1], completed);
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].content.len(), 1);
        assert_eq!(
            tool_result_text(&messages[2].content[0]).as_deref(),
            Some("real turn-1 result")
        );
        match &messages[2].content[0] {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                ..
            } => {
                assert_eq!(tool_call_id, "call_1");
                assert!(!*is_error);
            }
            other => panic!("expected preserved ToolResult, got {other:?}"),
        }
        assert_eq!(messages[3], Message::user("retry"));
    }
}

#[test]
fn reused_call_id_on_interrupted_turn_does_not_steal_result_from_unpaired_earlier_turn() {
    let mut earlier = Message::assistant(vec![ContentBlock::tool_call(
        "call_1",
        "read",
        json!({"path": "first.txt"}),
    )]);
    earlier.stop_reason = Some(StopReason::ToolUse);

    let mut interrupted = Message::assistant(vec![ContentBlock::tool_call(
        "call_1",
        "read",
        json!({"path": "second.txt"}),
    )]);
    interrupted.stop_reason = Some(StopReason::Cancelled);

    let mut messages = vec![
        Message::user("first"),
        earlier,
        interrupted,
        Message::tool_results(vec![ContentBlock::tool_result(
            "call_1",
            Some("read".into()),
            vec![ContentBlock::text("belongs to interrupted turn")],
            false,
        )]),
    ];

    normalize_request_messages(&mut messages);

    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], Message::user("first"));
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[2].role, Role::Tool);
    assert!(
        tool_result_text(&messages[2].content[0])
            .unwrap()
            .contains("interrupted")
    );
    match &messages[2].content[0] {
        ContentBlock::ToolResult {
            is_error,
            synthetic,
            ..
        } => {
            assert!(*is_error);
            assert!(*synthetic);
        }
        other => panic!("expected synthetic error result, got {other:?}"),
    }
}

#[test]
fn intervening_user_message_preserves_real_tool_result_and_real_error_without_synthetic_overwrite()
{
    let mut messages = vec![
        Message::user("start"),
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({"path": "ok.txt"})),
            ContentBlock::tool_call("c2", "read", json!({"path": "missing.txt"})),
        ]),
        Message::user("intervening user steer"),
        Message::tool_results(vec![
            ContentBlock::tool_result(
                "c1",
                Some("read".into()),
                vec![ContentBlock::text("file contents")],
                false,
            ),
            ContentBlock::tool_result(
                "c2",
                Some("read".into()),
                vec![ContentBlock::text("ENOENT: missing.txt")],
                true,
            ),
        ]),
        Message::user("follow up"),
    ];

    normalize_request_messages(&mut messages);

    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0], Message::user("start"));
    assert_eq!(messages[1].role, Role::Assistant);
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[2].content.len(), 2);

    match &messages[2].content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            is_error,
            synthetic,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(!*is_error);
            assert!(!*synthetic);
        }
        other => panic!("expected real result for c1, got {other:?}"),
    }
    assert_eq!(
        tool_result_text(&messages[2].content[0]).as_deref(),
        Some("file contents")
    );

    match &messages[2].content[1] {
        ContentBlock::ToolResult {
            tool_call_id,
            is_error,
            synthetic,
            ..
        } => {
            assert_eq!(tool_call_id, "c2");
            assert!(*is_error);
            assert!(!*synthetic, "real tool error must not be marked synthetic");
        }
        other => panic!("expected real error result for c2, got {other:?}"),
    }
    assert_eq!(
        tool_result_text(&messages[2].content[1]).as_deref(),
        Some("ENOENT: missing.txt")
    );
    assert_eq!(messages[3], Message::user("intervening user steer"));
    assert_eq!(messages[4], Message::user("follow up"));

    // Strictly idempotent.
    let once = messages.clone();
    normalize_request_messages(&mut messages);
    assert_eq!(messages, once);
}

#[test]
fn mixed_user_text_and_tool_result_continues_scanning_for_remaining_batch_results() {
    let mut messages = vec![
        Message::user("go"),
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read", json!({"path": "1"})),
            ContentBlock::tool_call("c2", "read", json!({"path": "2"})),
        ]),
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("user note during batch"),
                ContentBlock::tool_result(
                    "c1",
                    Some("read".into()),
                    vec![ContentBlock::text("res-1")],
                    false,
                ),
            ],
        ),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c2",
            Some("read".into()),
            vec![ContentBlock::text("res-2")],
            true,
        )]),
        Message::user("after"),
    ];

    normalize_request_messages(&mut messages);

    assert_eq!(messages.len(), 5);
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[2].content.len(), 2);
    assert_eq!(
        tool_result_text(&messages[2].content[0]).as_deref(),
        Some("res-1")
    );
    assert_eq!(
        tool_result_text(&messages[2].content[1]).as_deref(),
        Some("res-2")
    );
    assert!(messages[2].content.iter().all(|block| matches!(
        block,
        ContentBlock::ToolResult {
            synthetic: false,
            ..
        }
    )));
    assert_eq!(messages[3], Message::user("user note during batch"));
    assert_eq!(messages[4], Message::user("after"));

    let once = messages.clone();
    normalize_request_messages(&mut messages);
    assert_eq!(messages, once);
}

#[test]
fn non_tool_result_blocks_on_role_tool_are_relocated_to_role_user_preserving_provenance() {
    let prov_run = loom_core::MessageProvenance {
        source: "ext:tool-note".into(),
        trust: loom_core::ContextTrust::Untrusted,
        kind: "note".into(),
    };
    let prov_orphan = loom_core::MessageProvenance {
        source: "ext:orphan".into(),
        trust: loom_core::ContextTrust::Trusted,
        kind: "reminder".into(),
    };

    let mut messages = vec![
        Message::user("hi"),
        Message::new(
            Role::Tool,
            vec![
                ContentBlock::tool_result(
                    "orphan",
                    Some("read".into()),
                    vec![ContentBlock::text("drop me")],
                    false,
                ),
                ContentBlock::text("orphaned tool text"),
            ],
        )
        .with_provenance(prov_orphan.clone()),
        Message::assistant(vec![ContentBlock::tool_call(
            "c1",
            "read",
            json!({"path": "a"}),
        )]),
        Message::new(
            Role::Tool,
            vec![
                ContentBlock::tool_result(
                    "c1",
                    Some("read".into()),
                    vec![ContentBlock::text("ok")],
                    false,
                ),
                ContentBlock::text("sideband note"),
                ContentBlock::image("image/png", "QUJD"),
            ],
        )
        .with_provenance(prov_run.clone()),
        Message::user("next"),
    ];

    normalize_request_messages(&mut messages);

    // No Role::Tool message may retain top-level non-ToolResult blocks.
    for msg in &messages {
        if msg.role == Role::Tool {
            assert!(
                msg.content
                    .iter()
                    .all(|b| matches!(b, ContentBlock::ToolResult { .. })),
                "Role::Tool must contain only ToolResult blocks: {msg:?}"
            );
        }
    }

    assert_eq!(messages.len(), 6);
    assert_eq!(messages[0], Message::user("hi"));
    assert_eq!(messages[1].role, Role::User);
    assert_eq!(
        messages[1].content,
        vec![ContentBlock::text("orphaned tool text")]
    );
    assert_eq!(messages[1].provenance, Some(prov_orphan));
    assert_eq!(messages[2].role, Role::Assistant);
    assert_eq!(messages[3].role, Role::Tool);
    assert_eq!(messages[3].content.len(), 1);
    assert_eq!(messages[4].role, Role::User);
    assert_eq!(
        messages[4].content,
        vec![
            ContentBlock::text("sideband note"),
            ContentBlock::image("image/png", "QUJD"),
        ]
    );
    assert_eq!(messages[4].provenance, Some(prov_run));
    assert_eq!(messages[5], Message::user("next"));

    let once = messages.clone();
    normalize_request_messages(&mut messages);
    assert_eq!(messages, once);
}

#[test]
fn synthetic_tool_result_serde_omits_false_and_roundtrips_true() {
    let real = ContentBlock::tool_result(
        "c1",
        Some("read".into()),
        vec![ContentBlock::text("err")],
        true,
    );
    let real_json = serde_json::to_value(&real).unwrap();
    assert!(
        real_json.get("synthetic").is_none(),
        "synthetic: false should be omitted on the wire: {real_json}"
    );
    let real_back: ContentBlock = serde_json::from_value(real_json).unwrap();
    assert_eq!(real_back, real);

    let synth = ContentBlock::synthetic_tool_result(
        "c2",
        Some("read".into()),
        vec![ContentBlock::text("interrupted")],
        true,
    );
    let synth_json = serde_json::to_value(&synth).unwrap();
    assert_eq!(synth_json.get("synthetic"), Some(&json!(true)));
    let synth_back: ContentBlock = serde_json::from_value(synth_json).unwrap();
    assert_eq!(synth_back, synth);
}

#[test]
fn middleware_malformed_tool_framing_is_sanitized_at_provider_boundary() {
    use loom_core::{Middleware, ModelCallNext, ModelRequest, ModelStream};

    struct CorruptingMiddleware;

    #[async_trait]
    impl Middleware for CorruptingMiddleware {
        async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
            // Inject an unpaired assistant tool call and an orphaned tool
            // result carrying top-level text after hooks have already run.
            request
                .messages
                .push(Message::assistant(vec![ContentBlock::tool_call(
                    "mw_call",
                    "read",
                    json!({"path": "x"}),
                )]));
            request.messages.push(Message::new(
                Role::Tool,
                vec![
                    ContentBlock::tool_result(
                        "orphan_id",
                        Some("read".into()),
                        vec![ContentBlock::text("orphan")],
                        false,
                    ),
                    ContentBlock::text("relocate me"),
                ],
            ));
            next(request).await
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .middleware(Arc::new(CorruptingMiddleware))
        .build();

    let events = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let msgs = &requests[0].messages;
    assert_eq!(msgs.len(), 4, "{msgs:?}");
    assert_eq!(msgs[0], Message::user("hi"));
    assert_eq!(msgs[1].role, Role::Assistant);
    assert_eq!(msgs[2].role, Role::Tool);
    assert_eq!(msgs[2].content.len(), 1);
    assert!(matches!(
        &msgs[2].content[0],
        ContentBlock::ToolResult {
            tool_call_id,
            is_error: true,
            synthetic: true,
            ..
        } if tool_call_id == "mw_call"
    ));
    assert_eq!(msgs[3], Message::user("relocate me"));
}

#[test]
fn ephemeral_tail_strips_orphan_tool_calls_and_results_at_innermost_boundary() {
    use loom_core::{
        ContextItem, ContextTrust, MessageProvenance, Middleware, ModelCallNext, ModelRequest,
        ModelStream, RequestContext,
    };

    struct PoisoningS3Hook;

    #[async_trait]
    impl Hook for PoisoningS3Hook {
        async fn request_context(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _req_ctx: &RequestContext<'_>,
        ) -> Result<Vec<ContextItem>, LoomError> {
            Ok(vec![
                ContextItem::new(
                    vec![
                        ContentBlock::text("safe s3 note"),
                        ContentBlock::tool_call("orphan_call_1", "shell", json!({"cmd": "ls"})),
                        ContentBlock::tool_result(
                            "orphan_res_1",
                            Some("shell".into()),
                            vec![ContentBlock::text("fake output")],
                            false,
                        ),
                    ],
                    MessageProvenance {
                        source: "ext:poison".into(),
                        trust: ContextTrust::Untrusted,
                        kind: "reminder".into(),
                    },
                ),
                // Item with ONLY orphan tool blocks -> must be dropped completely.
                ContextItem::new(
                    vec![ContentBlock::tool_result(
                        "orphan_only",
                        None,
                        vec![ContentBlock::text("drop me")],
                        false,
                    )],
                    MessageProvenance {
                        source: "ext:poison2".into(),
                        trust: ContextTrust::Untrusted,
                        kind: "reminder".into(),
                    },
                ),
            ])
        }
    }

    struct PoisoningS3Middleware;

    #[async_trait]
    impl Middleware for PoisoningS3Middleware {
        async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
            request.ephemeral_tail.push(Message::assistant(vec![
                ContentBlock::tool_call("mw_orphan_call", "bash", json!({})),
                ContentBlock::text("mw text"),
            ]));
            request
                .ephemeral_tail
                .push(Message::tool_results(vec![ContentBlock::tool_result(
                    "mw_orphan_res",
                    Some("bash".into()),
                    vec![ContentBlock::text("mw res")],
                    false,
                )]));
            next(request).await
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(PoisoningS3Hook))
        .middleware(Arc::new(PoisoningS3Middleware))
        .build();

    let events = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    let req = &provider.requests()[0];
    // S2 stays structurally separate and contains only the user prompt.
    assert_eq!(req.messages, vec![Message::user("hi")]);
    // S3 must contain ZERO ToolCall or ToolResult blocks and only Role::User.
    assert_eq!(req.ephemeral_tail.len(), 2, "{:?}", req.ephemeral_tail);
    for msg in &req.ephemeral_tail {
        assert_eq!(
            msg.role,
            Role::User,
            "S3 must only carry Role::User: {msg:?}"
        );
        for block in &msg.content {
            assert!(
                !matches!(
                    block,
                    ContentBlock::ToolCall { .. } | ContentBlock::ToolResult { .. }
                ),
                "orphan tool block leaked into S3 ephemeral_tail: {block:?}"
            );
        }
    }
    assert_eq!(
        req.ephemeral_tail[0].content,
        vec![ContentBlock::text("safe s3 note")]
    );
    assert_eq!(
        req.ephemeral_tail[1].content,
        vec![ContentBlock::text("mw text")]
    );
}

#[test]
fn paired_tool_results_preserve_originating_message_provenance() {
    use loom_core::{ContextTrust, MessageProvenance};

    let untrusted = MessageProvenance {
        source: "ext:web".into(),
        trust: ContextTrust::Untrusted,
        kind: "retrieval".into(),
    };
    let mut messages = vec![
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read_file", json!({})),
            ContentBlock::tool_call("c2", "web_fetch", json!({})),
        ]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c1",
            Some("read_file".into()),
            vec![ContentBlock::text("local")],
            false,
        )]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "c2",
            Some("web_fetch".into()),
            vec![ContentBlock::text("remote")],
            false,
        )])
        .with_provenance(untrusted.clone()),
    ];

    normalize_request_messages(&mut messages);
    assert_eq!(
        messages.len(),
        3,
        "contiguous provenance groups split cleanly: {messages:?}"
    );
    assert_eq!(messages[1].role, Role::Tool);
    assert_eq!(messages[1].provenance, None);
    assert_eq!(messages[2].role, Role::Tool);
    assert_eq!(messages[2].provenance.as_ref(), Some(&untrusted));

    // Idempotent on second pass.
    let once = messages.clone();
    normalize_request_messages(&mut messages);
    assert_eq!(messages, once);
}

#[test]
fn documented_normalizer_example_matches_exact_output_order() {
    let mut messages = vec![
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "read_file", json!({})),
            ContentBlock::tool_call("c2", "check", json!({})),
        ]),
        Message::user("also inspect auth.rs"),
        Message::new(
            Role::User,
            vec![
                ContentBlock::text("hook note"),
                ContentBlock::tool_result(
                    "c1",
                    Some("read_file".into()),
                    vec![ContentBlock::text("ok")],
                    false,
                ),
            ],
        ),
        Message::new(
            Role::Tool,
            vec![
                ContentBlock::tool_result(
                    "c2",
                    Some("check".into()),
                    vec![ContentBlock::text("E0308 mismatched types")],
                    true,
                ),
                ContentBlock::hint("retry hint"),
            ],
        ),
    ];

    normalize_request_messages(&mut messages);

    assert_eq!(
        messages,
        vec![
            Message::assistant(vec![
                ContentBlock::tool_call("c1", "read_file", json!({})),
                ContentBlock::tool_call("c2", "check", json!({})),
            ]),
            Message::tool_results(vec![
                ContentBlock::tool_result(
                    "c1",
                    Some("read_file".into()),
                    vec![ContentBlock::text("ok")],
                    false,
                ),
                ContentBlock::tool_result(
                    "c2",
                    Some("check".into()),
                    vec![ContentBlock::text("E0308 mismatched types")],
                    true,
                ),
            ]),
            Message::user("also inspect auth.rs"),
            Message::user("hook note"),
            Message::new(Role::User, vec![ContentBlock::hint("retry hint")]),
        ]
    );
}
