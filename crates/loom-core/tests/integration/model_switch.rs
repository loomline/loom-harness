use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, ExecutionMode,
    LoomError, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest, ModelSwitchSlot,
    PendingModelSwitch, RetryConfig, RetryMiddleware, Tool, ToolContext, ToolResult,
};
use serde_json::{Value, json};

type CallLog = Arc<Mutex<Vec<(String, Option<u32>)>>>;
type EventsFn = Box<dyn Fn(usize, &ModelRequest) -> Vec<ModelEvent> + Send + Sync>;

struct RecordingProvider {
    name: &'static str,
    calls: CallLog,
    events_fn: EventsFn,
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        self.name
    }

    fn stream(&self, request: ModelRequest) -> loom_core::ModelStream {
        let idx = {
            let mut calls = self.calls.lock().unwrap();
            let idx = calls.len();
            calls.push((request.model.clone(), request.params.max_tokens));
            idx
        };
        let events = (self.events_fn)(idx, &request);
        Box::pin(futures::stream::iter(events))
    }
}

struct SwitchDuringTool {
    slot: ModelSwitchSlot,
    provider_b: Arc<dyn ModelProvider>,
    applied: Arc<Mutex<Vec<String>>>,
    tool_completed: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for SwitchDuringTool {
    fn name(&self) -> &str {
        "slow_tool"
    }

    fn description(&self) -> &str {
        "Queues a mid-run model switch and completes normally."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let applied = self.applied.clone();
        let params = ModelParams {
            max_tokens: Some(256),
            ..ModelParams::default()
        };
        self.slot.request_switch(
            PendingModelSwitch::new(self.provider_b.clone(), "model-b", params).with_on_applied(
                Arc::new(move |model| {
                    applied.lock().unwrap().push(model.to_string());
                }),
            ),
        );
        self.tool_completed.store(true, Ordering::SeqCst);
        ToolResult::text("tool-ok")
    }
}

#[test]
fn model_switch_takes_effect_on_next_turn_without_aborting_tool() {
    let calls_a = Arc::new(Mutex::new(Vec::new()));
    let calls_b = Arc::new(Mutex::new(Vec::new()));
    let saw_tool_result_on_b = Arc::new(AtomicBool::new(false));
    let saw_flag = saw_tool_result_on_b.clone();

    let provider_a: Arc<dyn ModelProvider> = Arc::new(RecordingProvider {
        name: "provider-a",
        calls: calls_a.clone(),
        events_fn: Box::new(|_, _| {
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::tool_call("call-1", "slow_tool", json!({})),
            ]))]
        }),
    });
    let provider_b: Arc<dyn ModelProvider> = Arc::new(RecordingProvider {
        name: "provider-b",
        calls: calls_b.clone(),
        events_fn: Box::new(move |_, req| {
            let has_tool_ok = req.messages.iter().any(|msg| {
                msg.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolResult { content, .. } if content.iter().any(|c| matches!(c, ContentBlock::Text { text } if text == "tool-ok")))
                })
            });
            saw_flag.store(has_tool_ok, Ordering::SeqCst);
            vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("done-on-b"),
            ]))]
        }),
    });

    let slot = ModelSwitchSlot::new();
    let applied = Arc::new(Mutex::new(Vec::new()));
    let tool_completed = Arc::new(AtomicBool::new(false));
    let tool = Arc::new(SwitchDuringTool {
        slot: slot.clone(),
        provider_b,
        applied: applied.clone(),
        tool_completed: tool_completed.clone(),
    });

    let agent = Agent::builder(provider_a, "model-a")
        .params(ModelParams {
            max_tokens: Some(64),
            ..ModelParams::default()
        })
        .tool(tool)
        .model_switch(slot.clone())
        .build();

    let (mut run, _steer) = agent.start(vec![], "hi", CancellationToken::new()).unwrap();
    let events: Vec<AgentEvent> = futures::executor::block_on(async {
        let mut out = Vec::new();
        while let Some(ev) = run.next().await {
            out.push(ev);
        }
        out
    });

    assert!(tool_completed.load(Ordering::SeqCst));
    assert!(saw_tool_result_on_b.load(Ordering::SeqCst));
    assert_eq!(*calls_a.lock().unwrap(), vec![("model-a".into(), Some(64))]);
    assert_eq!(
        *calls_b.lock().unwrap(),
        vec![("model-b".into(), Some(256))]
    );
    assert_eq!(*applied.lock().unwrap(), vec!["model-b".to_string()]);
    assert!(!slot.is_pending());
    assert!(matches!(
        events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    ));
}

#[test]
fn retry_middleware_does_not_retry_quota_exhausted_but_retries_rate_limit() {
    let quota_attempts = Arc::new(AtomicUsize::new(0));
    let quota_counter = quota_attempts.clone();
    let quota_provider: Arc<dyn ModelProvider> = Arc::new(RecordingProvider {
        name: "quota-provider",
        calls: Arc::new(Mutex::new(Vec::new())),
        events_fn: Box::new(move |_, _| {
            quota_counter.fetch_add(1, Ordering::SeqCst);
            vec![ModelEvent::Error(LoomError::new(
                ErrorKind::QuotaExhausted,
                "insufficient quota",
            ))]
        }),
    });
    let quota_agent = Agent::builder(quota_provider, "m")
        .middleware(Arc::new(RetryMiddleware::new(RetryConfig {
            max_retries: 3,
            initial_backoff: std::time::Duration::ZERO,
            max_backoff: std::time::Duration::ZERO,
            jitter: false,
        })))
        .build();
    let (mut run, _) = quota_agent
        .start(vec![], "hi", CancellationToken::new())
        .unwrap();
    let quota_events: Vec<AgentEvent> =
        futures::executor::block_on(async { run.by_ref().collect().await });
    assert_eq!(quota_attempts.load(Ordering::SeqCst), 1);
    assert!(quota_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Error { error } if error.kind == ErrorKind::QuotaExhausted && !error.retryable
    )));

    let rl_attempts = Arc::new(AtomicUsize::new(0));
    let rl_counter = rl_attempts.clone();
    let rl_provider: Arc<dyn ModelProvider> = Arc::new(RecordingProvider {
        name: "rl-provider",
        calls: Arc::new(Mutex::new(Vec::new())),
        events_fn: Box::new(move |_, _| {
            let n = rl_counter.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                vec![ModelEvent::Error(LoomError::new(
                    ErrorKind::RateLimit,
                    "slow down",
                ))]
            } else {
                vec![ModelEvent::Message(Message::assistant(vec![
                    ContentBlock::text("recovered"),
                ]))]
            }
        }),
    });
    let rl_agent = Agent::builder(rl_provider, "m")
        .middleware(Arc::new(RetryMiddleware::new(RetryConfig {
            max_retries: 3,
            initial_backoff: std::time::Duration::ZERO,
            max_backoff: std::time::Duration::ZERO,
            jitter: false,
        })))
        .build();
    let (mut run, _) = rl_agent
        .start(vec![], "hi", CancellationToken::new())
        .unwrap();
    let rl_events: Vec<AgentEvent> =
        futures::executor::block_on(async { run.by_ref().collect().await });
    assert_eq!(rl_attempts.load(Ordering::SeqCst), 2);
    assert!(matches!(
        rl_events.last(),
        Some(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    ));
}
