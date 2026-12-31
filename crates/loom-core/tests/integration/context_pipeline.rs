use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ContextTransform, Hook,
    HookEvent, LoomError, Message, Middleware, MiddlewareContext, ModelEvent, ModelParams,
    ModelRequest, ModelStream, Next, PromptSection, Role, SystemPrompt, Tool, ToolContext,
    ToolResult, Verdict,
};
use loom_testing::ScriptedProvider;

fn run_all(agent: &Agent) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(vec![], "hello", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn block_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn message_text(message: &Message) -> String {
    block_text(&message.content)
}

fn log_index(log: &[String], needle: &str) -> usize {
    log.iter()
        .position(|entry| entry == needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in log {log:?}"))
}

struct ProbeTool {
    schema: Value,
}

#[async_trait]
impl Tool for ProbeTool {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "probe tool"
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("probe done")
    }
}

struct PipelineHook {
    log: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Vec<String>>>,
    tool_schema: Value,
}

#[async_trait]
impl Hook for PipelineHook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("on_system_prompt".into());
        sections.push(PromptSection::new("hook", "Hook", "hook body"));
        Ok(())
    }

    async fn transform_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("transform_context".into());
        let mut seen = self.seen.lock().unwrap();
        let sections = context
            .system_prompt
            .sections
            .iter()
            .map(|section| section.id.as_str())
            .collect::<Vec<_>>()
            .join(",");
        seen.push(format!("sections:{sections}"));
        let tools = context
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        seen.push(format!("tools:{tools}"));
        seen.push(format!(
            "tool_schema_matches:{}",
            context.tools.len() == 1 && context.tools[0].parameters == self.tool_schema
        ));
        seen.push(format!(
            "params:{:?}:{:?}",
            context.params.max_tokens, context.params.temperature
        ));
        let prompt = context.system_prompt.render();
        seen.push(format!(
            "prompt_has_all:{}",
            prompt.contains("base body")
                && prompt.contains("hook body")
                && prompt.contains("mw body")
        ));
        seen.push(format!("messages_before:{}", context.messages.len()));
        context.messages.push(Message::user("ctx-injected"));
        Ok(())
    }

    async fn convert_to_llm(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("convert_to_llm".into());
        messages.push(Message::user("llm-only"));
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
            .push("before_provider_request".into());
        let last = request
            .messages
            .last()
            .map(message_text)
            .unwrap_or_default();
        self.seen.lock().unwrap().push(format!(
            "request:{}:{}:{}:{}:{}:{}",
            request.model,
            request.system.as_deref().unwrap_or(""),
            request.messages.len(),
            request.tools.len(),
            request.params.max_tokens.unwrap_or(0),
            last,
        ));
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
        self.seen
            .lock()
            .unwrap()
            .push(format!("response:{}", message_text(message)));
        if let Some(ContentBlock::Text { text }) = message.content.first_mut() {
            text.push_str("-after");
        }
        Ok(())
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        let name = match event {
            HookEvent::AgentStart => "AgentStart",
            HookEvent::SystemPromptAssembled { .. } => "SystemPromptAssembled",
            HookEvent::TurnStart { .. } => "TurnStart",
            HookEvent::TurnEnd { .. } => "TurnEnd",
            HookEvent::ModelCallStart { .. } => "ModelCallStart",
            HookEvent::ModelCallEnd { .. } => "ModelCallEnd",
            HookEvent::AgentEnd { .. } => "AgentEnd",
            _ => "Other",
        };
        self.log.lock().unwrap().push(format!("event:{name}"));
        Ok(())
    }
}

struct PromptMiddleware {
    log: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for PromptMiddleware {
    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push("middleware_system_prompt".into());
        prompt.push(PromptSection::new("mw", "MW", "mw body"));
        next.call(prompt).await?
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        self.log
            .lock()
            .unwrap()
            .push("middleware_model_call".into());
        self.seen.lock().unwrap().push(format!(
            "mw_request:{}:{}:{}:{}:{}",
            request.model,
            request.system.as_deref().unwrap_or(""),
            request.messages.len(),
            request.tools.len(),
            request.params.max_tokens.unwrap_or(0),
        ));
        next.call(request).await.unwrap()
    }
}

#[test]
fn transform_context_sees_full_context_in_pipeline_order_on_scratch_copy() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let schema = json!({
        "type": "object",
        "properties": {"x": {"type": "integer"}},
    });
    let mut system_prompt = SystemPrompt::new();
    system_prompt.push(PromptSection::new("base", "Base", "base body"));
    let params = ModelParams {
        max_tokens: Some(77),
        temperature: Some(0.25),
        thinking: None,
        response_schema: None,
        ..Default::default()
    };
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "test-model")
        .system_prompt(system_prompt)
        .params(params)
        .tool(Arc::new(ProbeTool {
            schema: schema.clone(),
        }))
        .hook(Arc::new(PipelineHook {
            log: log.clone(),
            seen: seen.clone(),
            tool_schema: schema,
        }))
        .middleware(Arc::new(PromptMiddleware {
            log: log.clone(),
            seen: seen.clone(),
        }))
        .build();

    let events = run_all(&agent);

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let log = log.lock().unwrap().clone();
    let ordered = [
        "event:AgentStart",
        "on_system_prompt",
        "middleware_system_prompt",
        "transform_context",
        "event:SystemPromptAssembled",
        "convert_to_llm",
        "before_provider_request",
        "event:TurnStart",
        "event:ModelCallStart",
        "middleware_model_call",
        "after_provider_response",
        "event:ModelCallEnd",
        "event:TurnEnd",
    ];
    let positions: Vec<usize> = ordered
        .iter()
        .map(|needle| log_index(&log, needle))
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "unexpected hook/middleware order: {log:?}"
    );

    let seen = seen.lock().unwrap().clone();
    for expected in [
        "sections:base,hook,mw",
        "tools:probe",
        "tool_schema_matches:true",
        "params:Some(77):Some(0.25)",
        "prompt_has_all:true",
        "messages_before:1",
        "response:ok",
        "request:test-model:# Base",
    ] {
        assert!(
            seen.iter().any(|entry| entry.starts_with(expected)),
            "missing {expected:?} in {seen:?}"
        );
    }
    assert!(
        seen.iter().any(|entry| {
            entry.starts_with("request:test-model:") && entry.ends_with(":3:1:77:llm-only")
        }),
        "before_provider_request should see converted request: {seen:?}"
    );
    assert!(
        seen.iter().any(|entry| {
            entry.starts_with("mw_request:test-model:") && entry.ends_with(":3:1:77")
        }),
        "model_call middleware should see full request: {seen:?}"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    let system = request.system.as_deref().unwrap();
    assert!(system.contains("base body"));
    assert!(system.contains("hook body"));
    assert!(system.contains("mw body"));
    assert_eq!(request.tools.len(), 1);
    assert_eq!(request.tools[0].name, "probe");
    assert_eq!(request.params.max_tokens, Some(77));
    let texts: Vec<String> = request.messages.iter().map(message_text).collect();
    assert_eq!(texts, vec!["hello", "ctx-injected", "llm-only"]);

    let message_end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("assistant message end event");
    assert_eq!(message_text(&message_end), "ok-after");
}

struct ConvertOnlyHook {
    observed: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Hook for ConvertOnlyHook {
    async fn transform_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        self.observed.lock().unwrap().push(context.messages.clone());
        Ok(())
    }

    async fn convert_to_llm(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        for message in messages.iter_mut() {
            message
                .content
                .retain(|block| !matches!(block, ContentBlock::Custom { .. }));
        }
        messages.push(Message::user("llm-hint"));
        Ok(())
    }
}

#[test]
fn convert_to_llm_only_rewrites_request_copy_not_working_transcript() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "probe", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(ProbeTool {
            schema: json!({"type": "object"}),
        }))
        .hook(Arc::new(ConvertOnlyHook {
            observed: observed.clone(),
        }))
        .build();
    let context = vec![Message::new(
        Role::User,
        vec![
            ContentBlock::text("context"),
            ContentBlock::Custom {
                kind: "note".into(),
                data: json!({"hidden": true}),
            },
        ],
    )];
    let cancel = CancellationToken::new();
    let events = block_on(
        agent
            .start(context, "hello", cancel)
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

    let observed = observed.lock().unwrap().clone();
    assert_eq!(observed.len(), 2);
    assert!(matches!(
        observed[0][0].content.get(1),
        Some(ContentBlock::Custom { kind, .. }) if kind == "note"
    ));
    assert!(matches!(
        observed[1][0].content.get(1),
        Some(ContentBlock::Custom { kind, .. }) if kind == "note"
    ));
    assert!(observed.iter().flat_map(|m| m.iter()).all(|message| {
        !message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Text { text } if text == "llm-hint"))
    }));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(
            request
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .all(|block| !matches!(block, ContentBlock::Custom { .. }))
        );
        assert!(
            request
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .filter(|block| matches!(block, ContentBlock::Text { text } if text == "llm-hint"))
                .count()
                == 1
        );
    }
    assert_eq!(requests[0].messages.len(), 3);
    assert_eq!(requests[1].messages.len(), 5);
    let tool_results = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
        .count();
    assert_eq!(tool_results, 1);
}

struct FailingConvertHook;

#[async_trait]
impl Hook for FailingConvertHook {
    async fn convert_to_llm(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(
            loom_core::ErrorKind::InvalidRequest,
            "convert failed",
        ))
    }
}

#[test]
fn convert_to_llm_error_ends_run_before_provider_request() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingConvertHook))
        .build();

    let events = run_all(&agent);

    assert!(provider.requests().is_empty());
    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("error event");
    assert_eq!(error.message, "convert failed");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

struct GateHook {
    name: &'static str,
    decision: Verdict,
    log: Arc<Mutex<Vec<String>>>,
    capture: Option<Arc<Mutex<Option<String>>>>,
}

#[async_trait]
impl Hook for GateHook {
    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        self.log.lock().unwrap().push(self.name.to_string());
        if let Some(capture) = &self.capture {
            *capture.lock().unwrap() = Some(format!(
                "{}:{:?}:{}:{}:{}",
                request.model,
                request.system,
                request.messages.len(),
                request.tools.len(),
                request.params.max_tokens.unwrap_or(0),
            ));
        }
        Ok(self.decision.clone())
    }
}

#[test]
fn provider_gate_hooks_run_in_order_and_first_non_continue_wins() {
    for decision in [
        Verdict::Deny {
            reason: "blocked".into(),
        },
        Verdict::Ask {
            reason: "needs approval".into(),
        },
    ] {
        let expected = match &decision {
            Verdict::Deny { reason } => format!("model call denied: {reason}"),
            Verdict::Ask { reason } => format!("model call denied: approval required: {reason}"),
            Verdict::Continue => unreachable!(),
        };
        let log = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::new(Mutex::new(None));
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("unused"),
        )]]));
        let params = ModelParams {
            max_tokens: Some(42),
            ..Default::default()
        };
        let agent = Agent::builder(provider.clone(), "gate-model")
            .system_prompt(SystemPrompt::new())
            .params(params)
            .tool(Arc::new(ProbeTool {
                schema: json!({"type": "object"}),
            }))
            .hook(Arc::new(GateHook {
                name: "first",
                decision: Verdict::Continue,
                log: log.clone(),
                capture: Some(capture.clone()),
            }))
            .hook(Arc::new(GateHook {
                name: "second",
                decision,
                log: log.clone(),
                capture: None,
            }))
            .hook(Arc::new(GateHook {
                name: "third",
                decision: Verdict::Continue,
                log: log.clone(),
                capture: None,
            }))
            .build();

        let events = run_all(&agent);

        assert!(provider.requests().is_empty());
        assert_eq!(*log.lock().unwrap(), vec!["first", "second"]);
        let captured = capture.lock().unwrap().clone().unwrap();
        assert!(
            captured.starts_with("gate-model:") && captured.ends_with(":1:1:42"),
            "first hook should see normalized request: {captured}"
        );
        assert_eq!(
            events,
            vec![
                AgentEvent::AgentStart,
                AgentEvent::Error {
                    error: LoomError::new(loom_core::ErrorKind::Permission, expected),
                },
                AgentEvent::AgentEnd {
                    reason: AgentEndReason::Error
                },
            ]
        );
    }
}

struct LifecycleHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for LifecycleHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        let entry = match event {
            HookEvent::AgentStart => "AgentStart".to_string(),
            HookEvent::TurnStart { turn } => format!("TurnStart:{turn}"),
            HookEvent::TurnEnd { turn } => format!("TurnEnd:{turn}"),
            HookEvent::AgentEnd { .. } => "AgentEnd".to_string(),
            _ => return Ok(()),
        };
        self.log.lock().unwrap().push(entry);
        Ok(())
    }
}

#[test]
fn hook_turn_end_is_emitted_when_model_call_fails() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("boom"),
    )]]));
    let agent = Agent::builder(provider, "m")
        .hook(Arc::new(LifecycleHook { log: log.clone() }))
        .build();

    let events = run_all(&agent);

    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec!["AgentStart", "TurnStart:1", "TurnEnd:1", "AgentEnd"]
    );
}

#[test]
fn transform_context_does_not_mutate_canonical_working_messages_across_turns() {
    struct InjectOncePerAttemptHook {
        seen_counts: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait]
    impl Hook for InjectOncePerAttemptHook {
        async fn transform_context(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            context: &mut ContextTransform<'_>,
        ) -> Result<(), LoomError> {
            self.seen_counts
                .lock()
                .unwrap()
                .push(context.messages.len());
            // Mutate scratch copy: must NOT leak into canonical transcript on turn 2.
            context.messages.push(Message::user("ephemeral-ctx"));
            Ok(())
        }
    }

    let seen_counts = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "probe", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(ProbeTool {
            schema: json!({"type": "object"}),
        }))
        .hook(Arc::new(InjectOncePerAttemptHook {
            seen_counts: seen_counts.clone(),
        }))
        .build();

    let events = run_all(&agent);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );

    // Turn 1 starts with [user("hello")] (len 1).
    // Turn 2 starts with [user("hello"), assistant(tool_call), tool(result)] (len 3),
    // NOT len 4 with turn 1's "ephemeral-ctx".
    assert_eq!(*seen_counts.lock().unwrap(), vec![1, 3]);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .filter(|m| message_text(m) == "ephemeral-ctx")
            .count(),
        1
    );
    assert_eq!(
        requests[1]
            .messages
            .iter()
            .filter(|m| message_text(m) == "ephemeral-ctx")
            .count(),
        1,
        "ephemeral transform_context message must appear only once per request, never accumulate"
    );
}

#[test]
fn transform_input_runs_on_steered_inputs_and_requeues_raw_on_error() {
    use loom_core::AgentInput;

    struct PrefixOrFailInputHook {
        fail_on: Option<&'static str>,
    }

    #[async_trait]
    impl Hook for PrefixOrFailInputHook {
        async fn transform_input(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            input: &mut AgentInput,
        ) -> Result<(), LoomError> {
            for block in &mut input.content {
                if let ContentBlock::Text { text } = block {
                    if self.fail_on == Some(text.as_str()) {
                        return Err(LoomError::new(
                            loom_core::ErrorKind::InvalidRequest,
                            "bad steer",
                        ));
                    }
                    *text = format!("tx:{text}");
                }
            }
            Ok(())
        }
    }

    // Success case: both initial and steered inputs are transformed.
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(PrefixOrFailInputHook { fail_on: None }))
        .build();
    let (run, steer) = agent
        .start(vec![], "init", CancellationToken::new())
        .unwrap();
    assert!(steer.steer("steered"));
    let events: Vec<AgentEvent> = block_on(run.collect());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(message_text(&requests[0].messages[0]), "tx:init");
    assert_eq!(
        message_text(requests[1].messages.last().unwrap()),
        "tx:steered"
    );

    // Failure case: transform_input error on steer fails closed and requeues
    // the raw (untransformed) steered input.
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("unused"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(PrefixOrFailInputHook {
            fail_on: Some("reject-me"),
        }))
        .build();
    let (run, steer) = agent
        .start(vec![], "init", CancellationToken::new())
        .unwrap();
    assert!(steer.steer("reject-me"));
    let events: Vec<AgentEvent> = block_on(run.collect());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert_eq!(provider.requests().len(), 1);
    let undelivered = steer.drain_undelivered();
    assert_eq!(undelivered, vec![AgentInput::text("reject-me")]);
}
