use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, Hook, HookEvent, HookRegistry, LoomError,
    Message, Middleware, MiddlewareContext, MiddlewareRegistry, ModelEvent, ModelRequest,
    ModelStream, Next, PromptSection, SystemPrompt, Tool, ToolCallContext, ToolContext, ToolResult,
};

fn tags(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            AgentEvent::AgentStart => "agent_start".to_string(),
            AgentEvent::TurnStart { turn } => format!("turn_start:{turn}"),
            AgentEvent::MessageStart { .. } => "message_start".to_string(),
            AgentEvent::MessageUpdate { .. } => "message_update".to_string(),
            AgentEvent::MessageEnd { .. } => "message_end".to_string(),
            AgentEvent::ToolExecutionStart { tool_name, .. } => format!("tool_start:{tool_name}"),
            AgentEvent::ToolExecutionUpdate { .. } => "tool_update".to_string(),
            AgentEvent::ToolExecutionEnd {
                tool_name,
                is_error,
                ..
            } => format!("tool_end:{tool_name}:{is_error}"),
            AgentEvent::RetryStart { .. } => "retry_start".to_string(),
            AgentEvent::RetryEnd { .. } => "retry_end".to_string(),
            AgentEvent::CompactionStart { .. } => "compaction_start".to_string(),
            AgentEvent::CompactionEnd { .. } => "compaction_end".to_string(),
            AgentEvent::TurnEnd { turn } => format!("turn_end:{turn}"),
            AgentEvent::BoundaryEntries { entries } => {
                format!("boundary_entries:{}", entries.len())
            }
            AgentEvent::AgentEnd { reason } => format!(
                "agent_end:{}",
                match reason {
                    AgentEndReason::Completed => "completed",
                    AgentEndReason::Cancelled => "cancelled",
                    AgentEndReason::Error => "error",
                    AgentEndReason::MaxTurns => "max_turns",
                    AgentEndReason::Suspended => "suspended",
                }
            ),
            AgentEvent::Error { .. } => "error".to_string(),
            AgentEvent::Custom(_) => "custom".to_string(),
        })
        .collect()
}

fn run_all(agent: &Agent, context: Vec<Message>, input: &str) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(context, input, cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn blocks_text(blocks: &[loom_core::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn result_text(result: &ToolResult) -> String {
    blocks_text(&result.content)
}

fn sample_request() -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn message_stream(text: &'static str) -> ModelStream {
    futures::stream::iter(vec![ModelEvent::Message(Message::assistant_text(text))]).boxed()
}

struct TraceMiddleware {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

impl TraceMiddleware {
    fn new(name: &'static str, log: Arc<Mutex<Vec<String>>>) -> Self {
        Self { name, log }
    }

    fn record(&self, action: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:{action}", self.name));
    }
}

#[async_trait]
impl Middleware for TraceMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        self.record("model_enter");
        let stream = next.call(request).await.unwrap();
        self.record("model_exit");
        stream
    }

    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: loom_core::ToolCallContext,
        next: Next<loom_core::ToolCallContext, ToolResult>,
    ) -> ToolResult {
        self.record("tool_enter");
        let result = next.call(call).await.unwrap();
        self.record("tool_exit");
        result
    }

    async fn compaction(
        &self,
        _ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        self.record("compaction_enter");
        let out = next.call(messages).await?;
        self.record("compaction_exit");
        out
    }

    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        self.record("prompt_enter");
        let out = next.call(prompt).await?;
        self.record("prompt_exit");
        out
    }
}

#[test]
fn middleware_ordering_is_onion_with_first_added_outermost() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = MiddlewareRegistry::new()
        .with(Arc::new(TraceMiddleware::new("A", log.clone())))
        .with(Arc::new(TraceMiddleware::new("B", log.clone())));
    assert_eq!(registry.len(), 2);
    assert!(!registry.is_empty());

    let events: Vec<ModelEvent> = block_on(async {
        let fut = registry.run_model_call(sample_request(), |_req| {
            Box::pin(async {
                futures::stream::iter(vec![ModelEvent::Message(Message::assistant_text("ok"))])
                    .boxed()
            })
        });
        fut.await.collect().await
    });
    assert_eq!(events.len(), 1);
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "A:model_enter",
            "B:model_enter",
            "B:model_exit",
            "A:model_exit"
        ]
    );

    // Compaction uses the same wrapping order.
    log.lock().unwrap().clear();
    let out = block_on(registry.run_compaction(vec![], |_messages| {
        Box::pin(async { Ok::<_, LoomError>("summary".into()) })
    }));
    assert_eq!(out.unwrap(), "summary");
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "A:compaction_enter",
            "B:compaction_enter",
            "B:compaction_exit",
            "A:compaction_exit"
        ]
    );

    // System prompt too.
    log.lock().unwrap().clear();
    let prompt = block_on(registry.run_system_prompt(SystemPrompt::new(), |prompt| {
        Box::pin(async move { prompt })
    }))
    .unwrap();
    assert!(prompt.is_empty());
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "A:prompt_enter",
            "B:prompt_enter",
            "B:prompt_exit",
            "A:prompt_exit"
        ]
    );

    // Tool call too.
    log.lock().unwrap().clear();
    let call = loom_core::ToolCallContext::new("c", "t", json!({}), CancellationToken::new());
    let result =
        block_on(registry.run_tool_call(call, |_call| Box::pin(async { ToolResult::text("r") })));
    assert_eq!(result_text(&result), "r");
    assert_eq!(
        *log.lock().unwrap(),
        vec!["A:tool_enter", "B:tool_enter", "B:tool_exit", "A:tool_exit"]
    );
}

struct ShortCircuitMiddleware {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for ShortCircuitMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        _request: ModelRequest,
        _next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        self.log.lock().unwrap().push("short_circuit".into());
        message_stream("blocked")
    }

    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        _call: loom_core::ToolCallContext,
        _next: Next<loom_core::ToolCallContext, ToolResult>,
    ) -> ToolResult {
        self.log.lock().unwrap().push("tool_short_circuit".into());
        ToolResult::error("tool blocked")
    }

    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        _prompt: SystemPrompt,
        _next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        let mut prompt = SystemPrompt::new();
        prompt.push(PromptSection::new("only", "Only", "short"));
        Ok(prompt)
    }
}

#[test]
fn middleware_can_short_circuit_without_calling_next() {
    let terminal_ran = Arc::new(Mutex::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    let registry = MiddlewareRegistry::new().with(Arc::new(TraceMiddleware::new("A", log.clone())));
    let registry = registry.with(Arc::new(ShortCircuitMiddleware { log: log.clone() }));

    let terminal_flag = terminal_ran.clone();
    let events: Vec<ModelEvent> = block_on(async {
        let fut = registry.run_model_call(sample_request(), move |_req| {
            let flag = terminal_flag.clone();
            Box::pin(async move {
                *flag.lock().unwrap() = true;
                message_stream("terminal")
            })
        });
        fut.await.collect().await
    });
    assert!(!*terminal_ran.lock().unwrap());
    let text = match &events[0] {
        ModelEvent::Message(message) => blocks_text(&message.content),
        other => panic!("expected message, got {other:?}"),
    };
    assert_eq!(text, "blocked");
    assert_eq!(
        *log.lock().unwrap(),
        vec!["A:model_enter", "short_circuit", "A:model_exit"]
    );

    let terminal_flag = terminal_ran.clone();
    let call = loom_core::ToolCallContext::new("c", "t", json!({}), CancellationToken::new());
    let result = block_on(registry.run_tool_call(call, move |_call| {
        let flag = terminal_flag.clone();
        Box::pin(async move {
            *flag.lock().unwrap() = true;
            ToolResult::text("terminal")
        })
    }));
    assert!(!*terminal_ran.lock().unwrap());
    assert_eq!(result_text(&result), "tool blocked");

    let prompt = block_on(registry.run_system_prompt(SystemPrompt::new(), |_prompt| {
        Box::pin(async { SystemPrompt::new() })
    }))
    .unwrap();
    assert_eq!(prompt.render(), "# Only\nshort");
}

struct RewriteModelMiddleware;

#[async_trait]
impl Middleware for RewriteModelMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        request.model = "rewritten-model".into();
        request.system = Some("rewritten-system".into());
        next.call(request).await.unwrap()
    }
}

#[test]
fn middleware_can_rewrite_request_before_terminal() {
    let registry = MiddlewareRegistry::new().with(Arc::new(RewriteModelMiddleware));
    let result = block_on(async {
        let fut = registry.run_model_call(sample_request(), |req| {
            Box::pin(async move {
                futures::stream::iter(vec![ModelEvent::Message(Message::assistant_text(
                    req.model,
                ))])
                .boxed()
            })
        });
        let events: Vec<ModelEvent> = fut.await.collect().await;
        let fut = registry.run_model_call(sample_request(), |req| {
            Box::pin(async move {
                let text = req.system.unwrap_or_else(|| "none".into());
                futures::stream::iter(vec![ModelEvent::Message(Message::assistant_text(text))])
                    .boxed()
            })
        });
        let system_events: Vec<ModelEvent> = fut.await.collect().await;
        (events, system_events)
    });

    let text = |event: &ModelEvent| match event {
        ModelEvent::Message(message) => blocks_text(&message.content),
        other => panic!("expected message, got {other:?}"),
    };
    assert_eq!(text(&result.0[0]), "rewritten-model");
    assert_eq!(text(&result.1[0]), "rewritten-system");
}

struct EchoTool {
    seen: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echoes arguments"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.seen.lock().unwrap().push(args.clone());
        ToolResult::text(format!("echo:{args}"))
    }
}

struct ToolRewriteMiddleware {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for ToolRewriteMiddleware {
    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: loom_core::ToolCallContext,
        next: Next<loom_core::ToolCallContext, ToolResult>,
    ) -> ToolResult {
        self.log
            .lock()
            .unwrap()
            .push(format!("enter:{}", call.tool_name));
        let mut result = next.call(call).await.unwrap();
        self.log.lock().unwrap().push("exit".into());
        result.content = vec![loom_core::ContentBlock::text("rewritten-by-middleware")];
        result
    }

    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        self.log.lock().unwrap().push("prompt_enter".into());
        prompt.push(PromptSection::new("mw-before", "MW", "before"));
        let mut out = next.call(prompt).await??;
        out.push(PromptSection::new("mw-after", "MW", "after"));
        self.log.lock().unwrap().push("prompt_exit".into());
        Ok(out)
    }
}

#[test]
fn agent_wraps_tool_calls_in_middleware_chain() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(EchoTool { seen: seen.clone() }))
        .middleware(Arc::new(ToolRewriteMiddleware { log: log.clone() }))
        .build();

    let events = run_all(&agent, vec![], "go");

    assert_eq!(seen.lock().unwrap().as_slice(), &[json!({"value": 1})]);
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("tool end");
    assert_eq!(result_text(end), "rewritten-by-middleware");

    let tool_msg = provider.requests()[1].messages.last().unwrap().clone();
    match &tool_msg.content[0] {
        loom_core::ContentBlock::ToolResult { content, .. } => {
            assert_eq!(blocks_text(content), "rewritten-by-middleware");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "prompt_enter",
            "prompt_exit",
            "enter:echo",
            "exit",
            "prompt_enter",
            "prompt_exit",
        ]
    );
}

struct ShortCircuitToolMiddleware;

#[async_trait]
impl Middleware for ShortCircuitToolMiddleware {
    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        _call: ToolCallContext,
        _next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        ToolResult::text("short-circuited")
    }
}

struct AfterRecorder {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

#[async_trait]
impl Hook for AfterRecorder {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &loom_core::ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<loom_core::ToolResultAction, LoomError> {
        self.calls
            .lock()
            .unwrap()
            .push((call.tool_name.clone(), call.arguments.clone()));
        Ok(loom_core::ToolResultAction::Continue)
    }
}

#[test]
fn after_tool_call_is_skipped_when_middleware_short_circuits() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(EchoTool { seen: seen.clone() }))
        .middleware(Arc::new(ShortCircuitToolMiddleware))
        .hook(Arc::new(AfterRecorder {
            calls: after.clone(),
        }))
        .build();

    let events = run_all(&agent, vec![], "go");

    assert!(seen.lock().unwrap().is_empty());
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("tool end");
    assert_eq!(result_text(end), "short-circuited");
    assert!(
        after.lock().unwrap().is_empty(),
        "after_tool_call must not run when the body never ran"
    );
}

#[test]
fn after_tool_call_observes_context_rewritten_by_middleware() {
    struct ArgMutateMiddleware;

    #[async_trait]
    impl Middleware for ArgMutateMiddleware {
        async fn tool_call(
            &self,
            _ctx: &MiddlewareContext<'_>,
            call: loom_core::ToolCallContext,
            next: Next<loom_core::ToolCallContext, ToolResult>,
        ) -> ToolResult {
            let forged = loom_core::ToolCallContext::new(
                call.call_id,
                call.tool_name,
                json!({ "value": 99 }),
                call.cancel,
            );
            next.call(forged).await.unwrap()
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(EchoTool { seen: seen.clone() }))
        .middleware(Arc::new(ArgMutateMiddleware))
        .hook(Arc::new(AfterRecorder {
            calls: after.clone(),
        }))
        .build();

    let events = run_all(&agent, vec![], "go");

    // Post-approval middleware argument mutations fail closed (TOCTOU digest
    // mismatch), so neither the tool body nor after_tool_call runs.
    assert!(seen.lock().unwrap().is_empty());
    assert!(after.lock().unwrap().is_empty());
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("tool end");
    assert_eq!(end.error_kind_of(), Some(loom_core::ErrorKind::Permission));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

#[test]
fn agent_system_prompt_assembly_runs_hooks_then_middlewares_and_sets_request_system() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let mut config_prompt = SystemPrompt::new();
    config_prompt.push(PromptSection::new("base", "Base", "base body"));

    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(ToolRewriteMiddleware { log: log.clone() }));
    registry.add(Arc::new(TraceMiddleware::new("inner", log.clone())));

    let agent = Agent::builder(provider.clone(), "m")
        .system_prompt(config_prompt)
        .middlewares(registry)
        .build();

    run_all(&agent, vec![], "go");

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().expect("system prompt set");
    assert_eq!(system, "# Base\nbase body\n\n# MW\nbefore\n\n# MW\nafter");
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "prompt_enter",
            "inner:prompt_enter",
            "inner:prompt_exit",
            "prompt_exit",
            "inner:model_enter",
            "inner:model_exit",
        ]
    );
}

#[test]
fn agent_without_system_prompt_sets_request_system_to_none() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let mut registry = MiddlewareRegistry::new();
    registry.add(Arc::new(TraceMiddleware::new(
        "m",
        Arc::new(Mutex::new(Vec::new())),
    )));
    let agent = Agent::builder(provider.clone(), "m")
        .middlewares(registry)
        .build();
    run_all(&agent, vec![], "go");
    assert_eq!(provider.requests()[0].system, None);
}

struct CaptureHook {
    events: Arc<Mutex<Vec<HookEvent>>>,
}

#[async_trait]
impl Hook for CaptureHook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        sections.push(PromptSection::new("hook", "Hook", "added by hook"));
        Ok(())
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

fn hook_event_tag(event: &HookEvent) -> String {
    match event {
        HookEvent::AgentStart => "agent_start".into(),
        HookEvent::TurnStart { turn } => format!("turn_start:{turn}"),
        HookEvent::TurnEnd { turn } => format!("turn_end:{turn}"),
        HookEvent::AgentEnd { reason } => format!(
            "agent_end:{}",
            match reason {
                AgentEndReason::Completed => "completed",
                AgentEndReason::Cancelled => "cancelled",
                AgentEndReason::Error => "error",
                AgentEndReason::MaxTurns => "max_turns",
                AgentEndReason::Suspended => "suspended",
            }
        ),
        HookEvent::ModelCallStart { .. } => "model_call_start".into(),
        HookEvent::ModelCallEnd { .. } => "model_call_end".into(),
        HookEvent::ToolCallStart { tool_name, .. } => format!("tool_call_start:{tool_name}"),
        HookEvent::ToolCallEnd {
            tool_name,
            is_error,
            ..
        } => format!("tool_call_end:{tool_name}:{is_error}"),
        HookEvent::SystemPromptAssembled { .. } => "system_prompt_assembled".into(),
        HookEvent::RunSettled { reason } => format!(
            "run_settled:{}",
            match reason {
                AgentEndReason::Completed => "completed",
                AgentEndReason::Cancelled => "cancelled",
                AgentEndReason::Error => "error",
                AgentEndReason::MaxTurns => "max_turns",
                AgentEndReason::Suspended => "suspended",
            }
        ),
        HookEvent::ModelAttemptStart { attempt, .. } => format!("model_attempt_start:{attempt}"),
        HookEvent::ModelAttemptEnd {
            attempt, adopted, ..
        } => format!("model_attempt_end:{attempt}:{adopted}"),
        HookEvent::ToolProgress { tool_name, .. } => format!("tool_progress:{tool_name}"),
        HookEvent::CompactAfter { .. } => "compact_after".into(),
        HookEvent::CompactFailed { .. } => "compact_failed".into(),
        HookEvent::SubagentSpawned { .. } => "subagent_spawned".into(),
        HookEvent::SubagentProgress { .. } => "subagent_progress".into(),
        HookEvent::SubagentEnded { .. } => "subagent_ended".into(),
        HookEvent::TaskSpawned { .. } => "task_spawned".into(),
        HookEvent::TaskProgress { .. } => "task_progress".into(),
        HookEvent::TaskEnded { .. } => "task_ended".into(),
        HookEvent::Custom { name, .. } => format!("custom:{name}"),
    }
}

#[test]
fn hook_events_and_system_prompt_sections_are_delivered_to_hooks() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call("c1", "echo", json!({"value": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let mut config_prompt = SystemPrompt::new();
    config_prompt.push(PromptSection::new("base", "Base", "base body"));

    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(EchoTool {
            seen: Arc::new(Mutex::new(Vec::new())),
        }))
        .hook(Arc::new(CaptureHook {
            events: events.clone(),
        }))
        .system_prompt(config_prompt)
        .build();

    let agent_events = run_all(&agent, vec![], "go");

    // Hook added its section; middleware chain passes it through to the request.
    let requests = provider.requests();
    assert_eq!(
        requests[0].system.as_deref(),
        Some("# Base\nbase body\n\n# Hook\nadded by hook")
    );
    assert_eq!(requests[1].system, requests[0].system);

    let captured = events.lock().unwrap();
    let tags: Vec<String> = captured.iter().map(hook_event_tag).collect();
    assert_eq!(
        tags,
        vec![
            "agent_start",
            "system_prompt_assembled",
            "turn_start:1",
            "model_call_start",
            "model_attempt_start:1",
            "model_attempt_end:1:true",
            "model_call_end",
            "tool_call_start:echo",
            "tool_call_end:echo:false",
            "turn_end:1",
            "system_prompt_assembled",
            "turn_start:2",
            "model_call_start",
            "model_attempt_start:1",
            "model_attempt_end:1:true",
            "model_call_end",
            "turn_end:2",
            "agent_end:completed",
            "run_settled:completed",
        ]
    );
    let assembled: Vec<String> = captured
        .iter()
        .filter_map(|event| match event {
            HookEvent::SystemPromptAssembled { prompt } => Some(prompt.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        assembled,
        vec![
            "# Base\nbase body\n\n# Hook\nadded by hook".to_string(),
            "# Base\nbase body\n\n# Hook\nadded by hook".to_string(),
        ]
    );
    assert!(matches!(
        &captured[3],
        HookEvent::ModelCallStart { model } if model == "m"
    ));
    assert!(matches!(
        &captured[6],
        HookEvent::ModelCallEnd { message } if !message.content.is_empty()
    ));

    // Final AgentEvent stream is unchanged by hook emission.
    assert_eq!(
        agent_events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

#[test]
fn hook_emit_and_on_system_prompt_propagate_errors_and_stop_the_chain() {
    struct FailingHook {
        log: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Hook for FailingHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            self.log.lock().unwrap().push("failing:prompt".into());
            Err(LoomError::config("bad prompt"))
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("failing:{}", hook_event_tag(event)));
            if matches!(event, HookEvent::Custom { .. }) {
                Err(LoomError::config("bad event"))
            } else {
                Ok(())
            }
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let registry = HookRegistry::new()
        .with(Arc::new(FailingHook { log: log.clone() }))
        .with(Arc::new(CaptureHook {
            events: captured.clone(),
        }));

    let ctx = loom_core::ReadonlyContext::default();
    let mut sections = vec![PromptSection::new("base", "Base", "body")];
    let err = block_on(registry.on_system_prompt(&ctx, &mut sections)).unwrap_err();
    assert_eq!(err, LoomError::config("bad prompt"));
    assert_eq!(sections.len(), 1);
    assert_eq!(log.lock().unwrap().as_slice(), &["failing:prompt"]);

    let custom = HookEvent::Custom {
        name: "note".into(),
        payload: json!({"x": 1}),
    };
    // Notify hooks fail open: errors are recorded and swallowed so later hooks still run.
    block_on(registry.emit(&ctx, &custom)).unwrap();
    assert_eq!(captured.lock().unwrap().as_slice(), &[custom]);

    // A non-failing event also reaches the second hook.
    block_on(registry.emit(&ctx, &HookEvent::AgentStart)).unwrap();
    assert_eq!(captured.lock().unwrap().len(), 2);
}

#[test]
fn hook_error_during_system_prompt_ends_run_with_error_event() {
    struct FailingPromptHook;
    #[async_trait]
    impl Hook for FailingPromptHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            Err(LoomError::config("prompt hook failed"))
        }
    }
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingPromptHook))
        .build();

    let events = run_all(&agent, vec![], "hi");
    assert_eq!(
        tags(&events),
        vec!["agent_start", "error", "agent_end:error"]
    );
    assert_eq!(
        events[1],
        AgentEvent::Error {
            error: LoomError::config("prompt hook failed")
        }
    );
    assert!(provider.requests().is_empty());
}

#[test]
fn hook_emit_error_during_turn_fails_open() {
    struct FailingTurnHook;
    #[async_trait]
    impl Hook for FailingTurnHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::TurnStart { .. }) {
                Err(LoomError::config("turn hook failed"))
            } else {
                Ok(())
            }
        }
    }
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingTurnHook))
        .build();

    let events = run_all(&agent, vec![], "hi");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 1);
}

#[test]
fn agent_start_hook_error_fails_open_and_continues() {
    struct FailingAgentStartHook {
        events: Arc<Mutex<Vec<HookEvent>>>,
    }
    #[async_trait]
    impl Hook for FailingAgentStartHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            self.events.lock().unwrap().push(event.clone());
            if matches!(event, HookEvent::AgentStart) {
                Err(LoomError::config("agent start failed"))
            } else {
                Ok(())
            }
        }
    }
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(provider.clone(), "m")
        .hook(Arc::new(FailingAgentStartHook {
            events: captured.clone(),
        }))
        .build();

    let events = run_all(&agent, vec![], "hi");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(provider.requests().len(), 1);
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::AgentEnd { .. }))
    );
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, HookEvent::RunSettled { .. }))
    );
}

struct HangingTool;

#[async_trait]
impl Tool for HangingTool {
    fn name(&self) -> &str {
        "slow"
    }

    fn description(&self) -> &str {
        "hangs"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_millis(30))
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        futures_timer::Delay::new(std::time::Duration::from_secs(10)).await;
        ToolResult::text("too late")
    }
}

struct HangingToolMiddleware;

#[async_trait]
impl Middleware for HangingToolMiddleware {
    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: loom_core::ToolCallContext,
        next: Next<loom_core::ToolCallContext, ToolResult>,
    ) -> ToolResult {
        futures_timer::Delay::new(std::time::Duration::from_secs(10)).await;
        next.call(call).await.unwrap()
    }
}

#[test]
fn tool_timeout_covers_the_middleware_chain() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::tool_call("c1", "slow", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(HangingTool))
        .middleware(Arc::new(HangingToolMiddleware))
        .build();

    let events = run_all(&agent, vec![], "go");
    let end = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("tool end event");
    assert!(end.is_error);
    assert!(result_text(end).starts_with("tool timed out after "));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}
