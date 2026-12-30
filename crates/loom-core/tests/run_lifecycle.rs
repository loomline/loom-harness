use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, Hook, HookEvent,
    LoomError, Message, ModelEvent, Role, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct CaptureTokenTool {
    name: &'static str,
    tokens: Arc<Mutex<Vec<CancellationToken>>>,
}

#[async_trait]
impl Tool for CaptureTokenTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "captures its call token and blocks until cancelled"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        self.tokens.lock().unwrap().push(ctx.cancel.clone());
        ctx.cancel.cancelled().await;
        ToolResult::error_kind(ErrorKind::Cancelled, "cancelled")
    }
}

struct RecordingHook {
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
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

struct SimpleTool {
    name: &'static str,
}

#[async_trait]
impl Tool for SimpleTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "simple ok tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct FailAfterProviderResponse;

#[async_trait]
impl Hook for FailAfterProviderResponse {
    async fn after_provider_response(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _message: &mut Message,
    ) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "post-message policy stop",
        ))
    }
}

#[test]
fn concurrent_start_on_agent_and_clone_is_rejected_until_dropped() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let agent = Agent::builder(provider, "m").build();
    let clone = agent.clone();

    let (run, _steer) = agent
        .start(vec![], "one", CancellationToken::new())
        .expect("first start succeeds");
    assert!(
        agent
            .start(vec![], "dup", CancellationToken::new())
            .is_err()
    );
    assert!(
        clone
            .start(vec![], "dup2", CancellationToken::new())
            .is_err()
    );

    drop(run);

    let (run2, _steer2) = clone
        .start(vec![], "two", CancellationToken::new())
        .expect("start succeeds after first run drops");
    let events: Vec<AgentEvent> = block_on(run2.collect());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}

#[test]
fn dropping_run_handle_cancels_parallel_tool_call_tokens() {
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "wait_a", json!({})),
            ContentBlock::tool_call("c2", "wait_b", json!({})),
        ]),
    )]]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(CaptureTokenTool {
            name: "wait_a",
            tokens: tokens.clone(),
        }))
        .tool(Arc::new(CaptureTokenTool {
            name: "wait_b",
            tokens: tokens.clone(),
        }))
        .build();
    let parent_cancel = CancellationToken::new();
    let (mut run, steer) = agent
        .start(vec![], "go", parent_cancel.clone())
        .expect("start succeeds");

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    for _ in 0..32 {
        let _ = run.poll_next_unpin(&mut cx);
        if tokens.lock().unwrap().len() == 2 {
            break;
        }
    }
    let captured = tokens.lock().unwrap().clone();
    assert_eq!(captured.len(), 2, "both parallel tools must have started");
    assert!(!captured[0].is_cancelled());
    assert!(!captured[1].is_cancelled());

    drop(run);

    assert!(!parent_cancel.is_cancelled());
    assert!(
        captured[0].is_cancelled(),
        "tool 1 token must cancel on drop"
    );
    assert!(
        captured[1].is_cancelled(),
        "tool 2 token must cancel on drop"
    );
    assert!(!steer.steer("late"), "steering must close on drop");
}

#[test]
fn stop_after_batch_completes_with_terminal_hooks_and_no_extra_turn() {
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("c1", "ping", json!({}))]),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(SimpleTool { name: "ping" }))
        .hook(Arc::new(RecordingHook {
            events: hook_events.clone(),
        }))
        .build();

    let (mut run, _steer) = agent
        .start(vec![], "go", CancellationToken::new())
        .expect("start succeeds");
    let mut events = Vec::new();
    while let Some(event) = block_on(run.next()) {
        if matches!(&event, AgentEvent::ToolExecutionEnd { .. }) {
            run.stop_after_batch();
        }
        events.push(event);
    }

    assert_eq!(provider.requests().len(), 1);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(
        *hook_events.lock().unwrap(),
        vec![
            "tool_end:ping".to_string(),
            "turn_end:1".to_string(),
            format!("agent_end:{:?}", AgentEndReason::Completed),
        ]
    );
}

#[test]
fn steer_handle_closes_atomically_at_turn_end_and_drains_undelivered_in_order() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("only one"),
    )]]));
    let agent = Agent::builder(provider, "m").max_turns(1).build();

    let (run, steer) = agent
        .start(vec![], "start", CancellationToken::new())
        .expect("start succeeds");
    assert!(steer.steer("first"));
    assert!(steer.steer("second"));

    let events: Vec<AgentEvent> = block_on(run.collect());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::MaxTurns
        })
    );
    assert!(!steer.steer("after end"));
    let drained = steer.drain_undelivered();
    assert_eq!(
        drained
            .into_iter()
            .map(|input| input.to_user_message())
            .collect::<Vec<_>>(),
        vec![Message::user("first"), Message::user("second")]
    );

    let provider2 = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let agent2 = Agent::builder(provider2, "m").build();
    let (run2, steer2) = agent2
        .start(vec![], "start", CancellationToken::new())
        .expect("start succeeds");
    let events2: Vec<AgentEvent> = block_on(run2.collect());
    assert_eq!(
        events2.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert!(!steer2.steer("late after completed"));
    assert!(steer2.drain_undelivered().is_empty());
}

#[test]
fn after_provider_response_error_emits_error_and_skips_tools() {
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call("c1", "ping", json!({}))]),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .tool(Arc::new(SimpleTool { name: "ping" }))
        .hook(Arc::new(RecordingHook {
            events: hook_events.clone(),
        }))
        .hook(Arc::new(FailAfterProviderResponse))
        .build();

    let (run, _steer) = agent
        .start(vec![], "go", CancellationToken::new())
        .expect("start succeeds");
    let events: Vec<AgentEvent> = block_on(run.collect());

    let msg_end_pos = events
        .iter()
        .position(|event| matches!(event, AgentEvent::MessageEnd { message } if message.role == Role::Assistant))
        .expect("assistant MessageEnd must be emitted");
    let error_pos = events
        .iter()
        .position(|event| matches!(event, AgentEvent::Error { .. }))
        .expect("Error must be emitted");
    assert!(error_pos < msg_end_pos);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolExecutionStart { .. })),
        "tool calls must not execute after after_provider_response fails"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert_eq!(
        *hook_events.lock().unwrap(),
        vec![
            "turn_end:1".to_string(),
            format!("agent_end:{:?}", AgentEndReason::Error),
        ]
    );
}

#[test]
fn derived_agent_runs_concurrently_while_clone_is_rejected() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("parent"))],
        vec![ModelEvent::Message(Message::assistant_text("replaced"))],
        vec![ModelEvent::Message(Message::assistant_text("params"))],
        vec![ModelEvent::Message(Message::assistant_text("added"))],
    ]));
    let agent = Agent::builder(provider, "m").build();
    let clone = agent.clone();
    let derived_replaced = agent.with_replaced_tool(Arc::new(SimpleTool { name: "ping" }));
    let derived_params = agent.with_params(loom_core::ModelParams::default());
    let derived_added = agent.with_additional_tool(Arc::new(SimpleTool { name: "extra" }));

    let (parent_run, _parent_steer) = agent
        .start(vec![], "parent", CancellationToken::new())
        .expect("parent start succeeds");
    assert!(
        clone
            .start(vec![], "clone", CancellationToken::new())
            .is_err(),
        "clone shares in_flight with parent"
    );

    let (r1, _) = derived_replaced
        .start(vec![], "replaced", CancellationToken::new())
        .expect("with_replaced_tool gets independent in_flight");
    let (r2, _) = derived_params
        .start(vec![], "params", CancellationToken::new())
        .expect("with_params gets independent in_flight");
    let (r3, _) = derived_added
        .start(vec![], "added", CancellationToken::new())
        .expect("with_additional_tool gets independent in_flight");

    for run in [parent_run, r1, r2, r3] {
        let events: Vec<AgentEvent> = block_on(run.collect());
        assert_eq!(
            events.last(),
            Some(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed
            })
        );
    }
}

#[test]
fn try_steer_with_skips_builder_once_closed() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider, "m").build();
    let (run, steer) = agent
        .start(vec![], "go", CancellationToken::new())
        .expect("start succeeds");
    let mut called = 0usize;
    let res: Result<Option<&str>, ()> = steer.try_steer_with(|| {
        called += 1;
        Ok((loom_core::AgentInput::text("hi"), "accepted"))
    });
    assert_eq!(res, Ok(Some("accepted")));
    assert_eq!(called, 1);

    steer.close();
    let res2: Result<Option<&str>, ()> = steer.try_steer_with(|| {
        called += 1;
        Ok((loom_core::AgentInput::text("late"), "should-not-run"))
    });
    assert_eq!(res2, Ok(None));
    assert_eq!(called, 1, "builder must not run when steering is closed");
    drop(run);
}

#[test]
fn dropping_drained_run_handle_does_not_clear_in_flight_for_subsequent_run() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let agent = Agent::builder(provider, "m").build();

    let (mut run1, _steer1) = agent
        .start(vec![], "one", CancellationToken::new())
        .expect("run1 starts");
    // Drain run1 to None WITHOUT dropping run1 yet.
    while block_on(run1.next()).is_some() {}

    // Starting run2 succeeds because run1 released in_flight when drained to None.
    let (run2, _steer2) = agent
        .start(vec![], "two", CancellationToken::new())
        .expect("run2 starts while drained run1 is still alive");

    // Dropping the already-drained run1 must NOT clear agent.in_flight for run2!
    drop(run1);

    let err = agent
        .start(vec![], "three", CancellationToken::new())
        .err()
        .expect("run3 must be rejected while run2 is still active");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    let events: Vec<AgentEvent> = block_on(run2.collect());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
}
