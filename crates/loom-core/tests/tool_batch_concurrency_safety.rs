use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEvent, CancellationToken, ContentBlock, ExecutionMode, Hook, HookEvent, LoomError,
    Message, ModelEvent, Tool, ToolContext, ToolResult,
};
use loom_testing::ScriptedProvider;

struct ConcurrencyProbe {
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

impl ConcurrencyProbe {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                active: active.clone(),
                max_active: max_active.clone(),
            }),
            active,
            max_active,
        )
    }
}

#[async_trait]
impl Tool for ConcurrencyProbe {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "concurrency probe"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(current, Ordering::SeqCst);
        futures_timer::Delay::new(Duration::from_millis(20)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        ToolResult::text("probe done")
    }
}

#[test]
fn concurrency_unsafe_parallel_tool_forces_sequential_batch() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "probe", json!({})),
            ContentBlock::tool_call("c2", "probe", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let (probe, _active, max_active) = ConcurrencyProbe::new();
    let agent = Agent::builder(provider, "m").tool(probe).build();

    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "go", cancel).unwrap().0.collect());

    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "a tool reporting is_concurrency_safe() == false must serialize the batch"
    );
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
}

struct LateStartTool {
    start_rx: Arc<Mutex<Option<futures::channel::oneshot::Receiver<()>>>>,
}

#[async_trait]
impl Tool for LateStartTool {
    fn name(&self) -> &str {
        "a"
    }

    fn description(&self) -> &str {
        "waits until the sibling started"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let rx = self.start_rx.lock().unwrap().take();
        if let Some(rx) = rx {
            let _ = rx.await;
        }
        ToolResult::text("a done")
    }
}

struct RecordCancelTool {
    started: Arc<Mutex<Option<CancellationToken>>>,
    start_tx: Arc<Mutex<Option<futures::channel::oneshot::Sender<()>>>>,
}

#[async_trait]
impl Tool for RecordCancelTool {
    fn name(&self) -> &str {
        "b"
    }

    fn description(&self) -> &str {
        "records its call token and waits for cancellation"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        *self.started.lock().unwrap() = Some(ctx.cancel.clone());
        if let Some(tx) = self.start_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        ctx.cancel.cancelled().await;
        ToolResult::text("b cancelled")
    }
}

struct FailToolEndHook;

#[async_trait]
impl Hook for FailToolEndHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        if let HookEvent::ToolCallEnd { tool_name, .. } = event
            && tool_name == "a"
        {
            // Normal Notify errors fail open; a panic aborts the batch and
            // must cancel sibling tool tokens.
            panic!("tool end hook failed");
        }
        Ok(())
    }
}

#[test]
fn parallel_batch_cancels_sibling_tokens_when_hook_fails() {
    let (tx, rx) = futures::channel::oneshot::channel();
    let started = Arc::new(Mutex::new(None));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![
            ContentBlock::tool_call("c1", "a", json!({})),
            ContentBlock::tool_call("c2", "b", json!({})),
        ]),
    )]]));
    let agent = Agent::builder(provider, "m")
        .tool(Arc::new(LateStartTool {
            start_rx: Arc::new(Mutex::new(Some(rx))),
        }))
        .tool(Arc::new(RecordCancelTool {
            started: started.clone(),
            start_tx: Arc::new(Mutex::new(Some(tx))),
        }))
        .hook(Arc::new(FailToolEndHook))
        .build();

    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "go", cancel).unwrap().0.collect());

    let token = started
        .lock()
        .unwrap()
        .clone()
        .expect("sibling tool must have started");
    assert!(
        token.is_cancelled(),
        "aborting a parallel batch must cancel sibling call tokens"
    );
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
}
