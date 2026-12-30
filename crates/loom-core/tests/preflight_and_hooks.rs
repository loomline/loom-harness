use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, ExecutionMode,
    Hook, HookEvent, LoomError, Message, ModelEvent, PermissionBroker, PermissionDecision,
    PermissionPolicy, PermissionRequest, StopReason, Tool, ToolCallPayload, ToolContext, ToolGate,
    ToolResult, ToolResultAction,
};
use loom_testing::ScriptedProvider;

fn run_all(agent: &Agent) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

fn tool_result(events: &[AgentEvent], call_id: &str) -> ToolResult {
    events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                ..
            } if tool_call_id == call_id => Some(result.clone()),
            _ => None,
        })
        .expect("tool execution end event")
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

fn assert_completed(events: &[AgentEvent]) {
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

struct SchemaTool {
    name: &'static str,
    schema: Value,
    mode: ExecutionMode,
    executed: Arc<Mutex<Vec<Value>>>,
    log: Option<Arc<Mutex<Vec<String>>>>,
}

impl SchemaTool {
    fn new(name: &'static str, schema: Value) -> (Arc<Self>, Arc<Mutex<Vec<Value>>>) {
        let executed = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                name,
                schema,
                mode: ExecutionMode::Parallel,
                executed: executed.clone(),
                log: None,
            }),
            executed,
        )
    }

    fn sequential(self: Arc<Self>) -> Arc<Self> {
        let mut tool = Arc::try_unwrap(self).ok().expect("unique tool");
        tool.mode = ExecutionMode::Sequential;
        Arc::new(tool)
    }

    fn logging(self: Arc<Self>, log: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        let mut tool = Arc::try_unwrap(self).ok().expect("unique tool");
        tool.log = Some(log);
        Arc::new(tool)
    }
}

#[async_trait]
impl Tool for SchemaTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "schema test tool"
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        self.executed.lock().unwrap().push(args);
        if let Some(log) = &self.log {
            log.lock().unwrap().push(format!("exec:{}", self.name));
        }
        if self.name == "failure" {
            ToolResult::error("original failure")
        } else {
            ToolResult::text(format!("ran {}", self.name))
        }
    }
}

fn calc_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "count": {"type": "integer"},
            "ratio": {"type": "number"},
            "enabled": {"type": "boolean"},
            "label": {"type": "string"},
        },
        "required": ["count", "enabled"],
        "additionalProperties": false,
    })
}

fn call_provider(call_id: &str, name: &str, arguments: Value) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(call_id, name, arguments),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]))
}

#[derive(Default)]
struct HookLog {
    before: Mutex<Vec<String>>,
    after: Mutex<Vec<String>>,
}

struct LoggingHook {
    log: Arc<HookLog>,
    rewrite: Option<Value>,
}

#[async_trait]
impl Hook for LoggingHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.log.before.lock().unwrap().push(call.tool_name.clone());
        if let Some(arguments) = &self.rewrite {
            call.arguments = arguments.clone();
        }
        Ok(ToolGate::Allow)
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.log.after.lock().unwrap().push(call.tool_name.clone());
        Ok(ToolResultAction::Continue)
    }
}

#[test]
fn preflight_coerces_schema_guided_strings_and_passes_coerced_arguments() {
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let provider = call_provider(
        "c1",
        "calc",
        json!({
            "count": "7",
            "ratio": " 2.5 ",
            "enabled": "TRUE",
            "label": "42",
        }),
    );
    let agent = Agent::builder(provider, "m").tool(tool).build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert_eq!(
        *executed.lock().unwrap(),
        vec![json!({"count": 7, "ratio": 2.5, "enabled": true, "label": "42"})]
    );
    let result = tool_result(&events, "c1");
    assert!(!result.is_error);
    assert_eq!(block_text(&result.content), "ran calc");
}

#[test]
fn invalid_arguments_fail_preflight_without_hooks_or_execution() {
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let log = Arc::new(HookLog::default());
    let provider = call_provider(
        "c1",
        "calc",
        json!({"count": "not-a-number", "enabled": "true"}),
    );
    let agent = Agent::builder(provider.clone(), "m")
        .tool(tool)
        .hook(Arc::new(LoggingHook {
            log: log.clone(),
            rewrite: None,
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(executed.lock().unwrap().is_empty());
    assert!(log.before.lock().unwrap().is_empty());
    assert!(log.after.lock().unwrap().is_empty());
    let result = tool_result(&events, "c1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert!(
        result
            .error
            .as_ref()
            .unwrap()
            .message
            .starts_with("invalid arguments for tool `calc`: "),
        "unexpected error: {:?}",
        result.error
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolExecutionStart { tool_call_id, .. } if tool_call_id == "c1"
        )),
        "preflight failure still emits a start event"
    );
    // The transcript carries the error tool result for the next turn.
    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, loom_core::Role::Tool);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult { is_error, .. } => assert!(*is_error),
        other => panic!("expected tool result, got {other:?}"),
    }
}

#[test]
fn unknown_tool_fails_before_hooks_and_validation() {
    let log = Arc::new(HookLog::default());
    let provider = call_provider("c1", "missing", json!({"anything": true}));
    let agent = Agent::builder(provider, "m")
        .hook(Arc::new(LoggingHook {
            log: log.clone(),
            rewrite: None,
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(log.before.lock().unwrap().is_empty());
    assert!(log.after.lock().unwrap().is_empty());
    let result = tool_result(&events, "c1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert_eq!(block_text(&result.content), "unknown tool: missing");
}

#[test]
fn malformed_schema_becomes_validation_error_without_panicking() {
    let (tool, executed) = SchemaTool::new("broken", json!({"type": 123}));
    let log = Arc::new(HookLog::default());
    let provider = call_provider("c1", "broken", json!({}));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .hook(Arc::new(LoggingHook {
            log: log.clone(),
            rewrite: None,
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(executed.lock().unwrap().is_empty());
    assert!(log.before.lock().unwrap().is_empty());
    let result = tool_result(&events, "c1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    let message = block_text(&result.content);
    assert!(
        message.starts_with("invalid arguments for tool `broken`: "),
        "unexpected message: {message}"
    );
    assert!(
        message.contains("invalid tool schema"),
        "unexpected message: {message}"
    );
}

#[test]
fn hook_rewrites_are_revalidated_before_execution() {
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let log = Arc::new(HookLog::default());
    let provider = call_provider("c1", "calc", json!({"count": "1", "enabled": true}));
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .hook(Arc::new(LoggingHook {
            log: log.clone(),
            rewrite: Some(json!({"count": "broken", "enabled": true})),
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(executed.lock().unwrap().is_empty());
    assert_eq!(*log.before.lock().unwrap(), vec!["calc"]);
    assert!(log.after.lock().unwrap().is_empty());
    let result = tool_result(&events, "c1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert!(block_text(&result.content).starts_with("invalid arguments for tool `calc`: "));
}

#[test]
fn hook_rewrites_to_unknown_tool_fail_without_execution() {
    struct RenameHook;
    #[async_trait]
    impl Hook for RenameHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            call.tool_name = "ghost".into();
            Ok(ToolGate::Allow)
        }
    }
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let agent = Agent::builder(
        call_provider("c1", "calc", json!({"count": "1", "enabled": true})),
        "m",
    )
    .tool(tool)
    .hook(Arc::new(RenameHook))
    .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(executed.lock().unwrap().is_empty());
    let result = tool_result(&events, "c1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert_eq!(block_text(&result.content), "unknown tool: ghost");
}

struct AskPolicy;

impl PermissionPolicy for AskPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::ask("needs approval")
    }
}

struct LoggingBroker {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl PermissionBroker for LoggingBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.log
            .lock()
            .unwrap()
            .push(format!("approve:{}", request.tool_name));
        PermissionDecision::Allow
    }
}

#[test]
fn preflight_gates_sequentially_in_source_order_before_execution() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (alpha, _) = SchemaTool::new("alpha", json!({"type": "object"}));
    let (beta, _) = SchemaTool::new("beta", json!({"type": "object"}));
    let alpha = alpha.logging(log.clone());
    let beta = beta.logging(log.clone());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "alpha", json!({})),
            ContentBlock::tool_call("c2", "beta", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let hook = LoggingHook {
        log: Arc::new(HookLog::default()),
        rewrite: None,
    };
    struct OrderedHook {
        log: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Hook for OrderedHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("before:{}", call.tool_name));
            Ok(ToolGate::Allow)
        }
    }
    let agent = Agent::builder(provider, "m")
        .tool(alpha)
        .tool(beta)
        .permission_policy(Arc::new(AskPolicy))
        .permission_broker(Arc::new(LoggingBroker { log: log.clone() }))
        .hook(Arc::new(OrderedHook { log: log.clone() }))
        .hook(Arc::new(hook))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    let entries = log.lock().unwrap().clone();
    assert_eq!(
        &entries[..4],
        &[
            "before:alpha",
            "approve:alpha",
            "before:beta",
            "approve:beta"
        ],
        "expected sequential preflight before any execution: {entries:?}"
    );
    assert!(entries[4..].contains(&"exec:alpha".to_string()));
    assert!(entries[4..].contains(&"exec:beta".to_string()));
    assert!(!tool_result(&events, "c1").is_error);
    assert!(!tool_result(&events, "c2").is_error);
}

#[test]
fn invalid_call_in_batch_does_not_block_later_calls_and_keeps_source_order() {
    let (bad, bad_executed) = SchemaTool::new("calc", calc_schema());
    let (good, good_executed) = SchemaTool::new("other", json!({"type": "object"}));
    let log = Arc::new(HookLog::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "calc", json!({"count": "x", "enabled": true})),
            ContentBlock::tool_call("c2", "other", json!({"value": 1})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider, "m")
        .tool(bad)
        .tool(good)
        .hook(Arc::new(LoggingHook {
            log: log.clone(),
            rewrite: None,
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(bad_executed.lock().unwrap().is_empty());
    assert_eq!(*good_executed.lock().unwrap(), vec![json!({"value": 1})]);
    assert_eq!(*log.before.lock().unwrap(), vec!["other"]);
    assert_eq!(*log.after.lock().unwrap(), vec!["other"]);
    let ends: Vec<(String, bool)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                is_error,
                ..
            } => Some((tool_call_id.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec![("c1".into(), true), ("c2".into(), false)]);
}

fn max_tokens_provider() -> Arc<ScriptedProvider> {
    let mut truncated = Message::assistant(vec![ContentBlock::tool_call(
        "c1",
        "calc",
        json!({"count": "1", "enabled": true}),
    )]);
    truncated.stop_reason = Some(StopReason::MaxTokens);
    Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(truncated)],
        vec![ModelEvent::Message(Message::assistant_text("recovered"))],
    ]))
}

#[test]
fn max_tokens_with_tool_calls_skips_tools_and_hooks_and_records_errors() {
    let provider = max_tokens_provider();
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let log = Arc::new(HookLog::default());
    let agent = Agent::builder(provider.clone(), "m")
        .tool(tool)
        .hook(Arc::new(LoggingHook {
            log: log.clone(),
            rewrite: None,
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert!(executed.lock().unwrap().is_empty());
    assert!(log.before.lock().unwrap().is_empty());
    assert!(log.after.lock().unwrap().is_empty());
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolExecutionStart { tool_call_id, tool_name, .. }
                if tool_call_id == "c1" && tool_name == "calc"
        )),
        "truncated tool call should still emit a start event"
    );
    let result = tool_result(&events, "c1");
    assert!(result.is_error);
    assert_eq!(result.error_kind_of(), Some(ErrorKind::InvalidRequest));
    let text = block_text(&result.content);
    assert!(
        text.contains("truncated by the token limit"),
        "unexpected message: {text}"
    );
    assert!(text.contains("not executed"), "unexpected message: {text}");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "loop continues for recovery");
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, loom_core::Role::Tool);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(*is_error);
            assert!(block_text(content).contains("truncated by the token limit"));
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

struct RewriteAfterHook {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RewriteAfterHook {
    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.calls.lock().unwrap().push(call.tool_name.clone());
        match call.tool_name.as_str() {
            "a" => {
                result.content = vec![ContentBlock::text("rewritten-content")];
                result.is_error = true;
                result.error = Some(LoomError::new(ErrorKind::Upstream, "hook error"));
            }
            "b" => {
                result.content = vec![ContentBlock::text("rewritten-success")];
                result.is_error = false;
                result.error = None;
            }
            _ => {}
        }
        Ok(ToolResultAction::Continue)
    }
}

fn assert_rewritten_results_persist(sequential: bool) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (a, a_executed) = SchemaTool::new("a", json!({"type": "object"}));
    let (b, b_executed) = SchemaTool::new("b", json!({"type": "object"}));
    let a = if sequential { a.sequential() } else { a };
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "a", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(a)
        .tool(b)
        .hook(Arc::new(RewriteAfterHook {
            calls: calls.clone(),
        }))
        .build();

    let events = run_all(&agent);

    assert_completed(&events);
    assert_eq!(a_executed.lock().unwrap().len(), 1);
    assert_eq!(b_executed.lock().unwrap().len(), 1);
    assert_eq!(*calls.lock().unwrap(), vec!["a", "b"]);

    let first = tool_result(&events, "c1");
    assert!(first.is_error);
    assert_eq!(block_text(&first.content), "rewritten-content");
    assert_eq!(first.error_kind_of(), Some(ErrorKind::Upstream));
    assert_eq!(first.error.as_ref().unwrap().message, "hook error");

    let second = tool_result(&events, "c2");
    assert!(!second.is_error);
    assert_eq!(block_text(&second.content), "rewritten-success");
    assert!(second.error.is_none());

    let requests = provider.requests();
    let tool_msg = requests[1].messages.last().unwrap();
    assert_eq!(tool_msg.role, loom_core::Role::Tool);
    match &tool_msg.content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(*is_error);
            assert_eq!(block_text(content), "rewritten-content");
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
            assert!(!*is_error);
            assert_eq!(block_text(content), "rewritten-success");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

#[test]
fn after_tool_call_rewrite_is_stored_in_sequential_batch() {
    assert_rewritten_results_persist(true);
}

#[test]
fn after_tool_call_rewrite_is_stored_in_parallel_batch() {
    assert_rewritten_results_persist(false);
}

struct CancelOnEventHook {
    event: &'static str,
    cancel: CancellationToken,
    after_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Hook for CancelOnEventHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if self.event == "before_tool_call" {
            self.cancel.cancel();
        }
        Ok(ToolGate::Allow)
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.after_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResultAction::Continue)
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        let matches = match event {
            HookEvent::ToolCallStart { .. } => self.event == "tool_call_start",
            HookEvent::ToolCallEnd { .. } => self.event == "tool_call_end",
            _ => false,
        };
        if matches {
            self.cancel.cancel();
        }
        Ok(())
    }
}

#[test]
fn cancel_from_tool_call_start_hook_prevents_sync_tool_execution() {
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let cancel = CancellationToken::new();
    let after_calls = Arc::new(AtomicUsize::new(0));
    let agent = Agent::builder(
        call_provider("c1", "calc", json!({"count": 1, "enabled": true})),
        "m",
    )
    .tool(tool)
    .hook(Arc::new(CancelOnEventHook {
        event: "tool_call_start",
        cancel: cancel.clone(),
        after_calls: after_calls.clone(),
    }))
    .build();

    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert!(executed.lock().unwrap().is_empty());
    assert_eq!(after_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert_eq!(
        tool_result(&events, "c1").error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
    assert!(events.contains(&AgentEvent::TurnEnd { turn: 1 }));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. }))
    );
}

#[test]
fn cancel_from_before_tool_call_hook_prevents_sync_tool_execution() {
    let (tool, executed) = SchemaTool::new("calc", calc_schema());
    let cancel = CancellationToken::new();
    let after_calls = Arc::new(AtomicUsize::new(0));
    let agent = Agent::builder(
        call_provider("c1", "calc", json!({"count": 1, "enabled": true})),
        "m",
    )
    .tool(tool)
    .hook(Arc::new(CancelOnEventHook {
        event: "before_tool_call",
        cancel: cancel.clone(),
        after_calls: after_calls.clone(),
    }))
    .build();

    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert!(executed.lock().unwrap().is_empty());
    assert_eq!(after_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert_eq!(
        tool_result(&events, "c1").error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
    assert!(events.contains(&AgentEvent::TurnEnd { turn: 1 }));
}

struct CancelOnNamedToolStart {
    tool_name: &'static str,
    cancel: CancellationToken,
}

#[async_trait]
impl Hook for CancelOnNamedToolStart {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        if let HookEvent::ToolCallStart { tool_name, .. } = event
            && tool_name == self.tool_name
        {
            self.cancel.cancel();
        }
        Ok(())
    }
}

#[test]
fn preflight_failure_result_is_preserved_when_later_call_cancels() {
    let (calc, calc_executed) = SchemaTool::new("calc", calc_schema());
    let (b, b_executed) = SchemaTool::new("b", json!({"type": "object"}));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "calc", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ]),
    )]]));
    let cancel = CancellationToken::new();
    let agent = Agent::builder(provider, "m")
        .tool(calc)
        .tool(b)
        .hook(Arc::new(CancelOnNamedToolStart {
            tool_name: "b",
            cancel: cancel.clone(),
        }))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert!(calc_executed.lock().unwrap().is_empty());
    assert!(b_executed.lock().unwrap().is_empty());
    let first = tool_result(&events, "c1");
    assert_eq!(first.error_kind_of(), Some(ErrorKind::InvalidRequest));
    assert!(block_text(&first.content).starts_with("invalid arguments for tool `calc`: "));
    assert_eq!(
        tool_result(&events, "c2").error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
    let tool_message = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == loom_core::Role::Tool => {
                Some(message)
            }
            _ => None,
        })
        .expect("tool result message");
    match &tool_message.content[0] {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "c1");
            assert!(*is_error);
            assert!(block_text(content).starts_with("invalid arguments for tool `calc`: "));
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

#[test]
fn sequential_batch_stops_execution_after_cancellation_but_closes_started_calls() {
    let (a, a_executed) = SchemaTool::new("a", json!({"type": "object"}));
    let (b, b_executed) = SchemaTool::new("b", json!({"type": "object"}));
    let a = a.sequential();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "a", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ]),
    )]]));
    let cancel = CancellationToken::new();
    let agent = Agent::builder(provider, "m")
        .tool(a)
        .tool(b)
        .hook(Arc::new(CancelOnEventHook {
            event: "tool_call_end",
            cancel: cancel.clone(),
            after_calls: Arc::new(AtomicUsize::new(0)),
        }))
        .build();

    let events = block_on(
        agent
            .start(vec![], "go", cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    );

    assert_eq!(a_executed.lock().unwrap().len(), 1);
    assert!(b_executed.lock().unwrap().is_empty());
    let ends: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec!["c1".to_string(), "c2".to_string()]);
    let first = tool_result(&events, "c1");
    assert!(!first.is_error);
    assert_eq!(block_text(&first.content), "ran a");
    assert_eq!(
        tool_result(&events, "c2").error_kind_of(),
        Some(ErrorKind::Cancelled)
    );
    let tool_message = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == loom_core::Role::Tool => {
                Some(message)
            }
            _ => None,
        })
        .expect("tool result message");
    let ids: Vec<String> = tool_message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec!["c1", "c2"]);
    assert!(events.contains(&AgentEvent::TurnEnd { turn: 1 }));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. }))
    );
}
