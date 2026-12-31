use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::oneshot;
use futures::executor::block_on;

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ErrorKind, ExecutionControl,
    ExecutionRef, LoomError, Message, MessageDelta, Middleware, MiddlewareContext, MiddlewarePoint,
    ModelEvent, ModelProvider, ModelRequest, ModelStream, Next, RetryConfig, RetryMiddleware,
    RetryOutcome, Role, StopReason,
};
use loom_testing::ScriptedProvider;

#[derive(Clone, Copy)]
enum Terminal {
    End,
    CancelError,
    ProviderError,
}

struct CancelAwareProvider {
    delta: Option<&'static str>,
    terminal: Terminal,
    fail_first: bool,
    attempts: Arc<AtomicUsize>,
    started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl CancelAwareProvider {
    fn new(delta: Option<&'static str>, terminal: Terminal) -> Self {
        Self {
            delta,
            terminal,
            fail_first: false,
            attempts: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Mutex::new(None)),
        }
    }

    fn fail_first(mut self) -> Self {
        self.fail_first = true;
        self
    }

    fn started_channel(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        *self.started.lock().unwrap() = Some(tx);
        rx
    }
}

impl ModelProvider for CancelAwareProvider {
    fn name(&self) -> &str {
        "cancel-aware"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_first && attempt == 0 {
            return futures::stream::once(async {
                ModelEvent::Error(LoomError::provider("transient"))
            })
            .boxed();
        }
        let cancel = request.attempt.cancel;
        let delta = self.delta;
        let terminal = self.terminal;
        let started = self.started.clone();
        async_stream::stream! {
            if let Some(delta) = delta {
                yield ModelEvent::TextDelta {
                    index: 0,
                    delta: delta.into(),
                };
            }
            if let Some(tx) = started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            cancel.cancelled().await;
            match terminal {
                Terminal::End => {}
                Terminal::CancelError => yield ModelEvent::Error(LoomError::cancel()),
                Terminal::ProviderError => {
                    yield ModelEvent::Error(LoomError::provider("interrupted"));
                }
            }
        }
        .boxed()
    }
}

fn fast_config() -> RetryConfig {
    RetryConfig::new(3, Duration::from_millis(1), Duration::from_millis(5)).with_jitter(false)
}

fn run_and_cancel_after_started(
    agent: &Agent,
    cancel: CancellationToken,
    started: oneshot::Receiver<()>,
) -> Vec<AgentEvent> {
    block_on(async {
        let collect = agent
            .start(vec![], "hi", cancel.clone())
            .unwrap()
            .0
            .collect::<Vec<_>>();
        let canceller = async move {
            started.await.expect("provider stream started");
            cancel.cancel();
        };
        let (events, ()) = futures::future::join(collect, canceller).await;
        events
    })
}

fn assert_cancelled_without_error(events: &[AgentEvent]) -> &Message {
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "cancellation must not surface an error event: {events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        }),
        "events: {events:?}"
    );
    let assistant = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => Some(message),
            _ => None,
        })
        .expect("assistant message end");
    assert_eq!(assistant.stop_reason, Some(StopReason::Cancelled));
    assistant
}

#[test]
fn cancel_aware_stream_end_plain_agent_ends_cancelled() {
    let provider = Arc::new(CancelAwareProvider::new(Some("partial"), Terminal::End));
    let started = provider.started_channel();
    let agent = Agent::builder(provider, "m").build();
    let cancel = CancellationToken::new();

    let events = run_and_cancel_after_started(&agent, cancel.clone(), started);

    let assistant = assert_cancelled_without_error(&events);
    assert_eq!(
        assistant.content,
        vec![loom_core::ContentBlock::text("partial")]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::MessageUpdate {
            delta: MessageDelta::TextDelta { delta, .. }
        } if delta == "partial"
    )));
}

#[test]
fn cancel_aware_stream_end_with_retry_ends_cancelled() {
    let provider = Arc::new(CancelAwareProvider::new(Some("partial"), Terminal::End));
    let started = provider.started_channel();
    let attempts = provider.attempts.clone();
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(RetryMiddleware::new(fast_config())))
        .build();
    let cancel = CancellationToken::new();

    let events = run_and_cancel_after_started(&agent, cancel.clone(), started);

    let assistant = assert_cancelled_without_error(&events);
    assert_eq!(
        assistant.content,
        vec![loom_core::ContentBlock::text("partial")]
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[test]
fn cancel_aware_stream_end_after_retry_emits_retry_end_cancelled() {
    let provider = Arc::new(CancelAwareProvider::new(None, Terminal::End).fail_first());
    let started = provider.started_channel();
    let attempts = provider.attempts.clone();
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(RetryMiddleware::new(fast_config())))
        .build();
    let cancel = CancellationToken::new();

    let events = run_and_cancel_after_started(&agent, cancel.clone(), started);

    let assistant = assert_cancelled_without_error(&events);
    assert!(assistant.content.is_empty());
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { attempt: 1, .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Cancelled
        }
    )));
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::RetryEnd {
            outcome: RetryOutcome::Exhausted | RetryOutcome::Succeeded,
            ..
        }
    )));
}

#[test]
fn cancel_aware_stream_cancel_error_event_ends_cancelled() {
    let provider = Arc::new(CancelAwareProvider::new(None, Terminal::CancelError));
    let started = provider.started_channel();
    let agent = Agent::builder(provider, "m").build();
    let cancel = CancellationToken::new();

    let events = run_and_cancel_after_started(&agent, cancel.clone(), started);

    assert_cancelled_without_error(&events);
}

#[test]
fn cancel_aware_stream_interrupted_provider_error_ends_cancelled() {
    let provider = Arc::new(CancelAwareProvider::new(
        Some("partial"),
        Terminal::ProviderError,
    ));
    let started = provider.started_channel();
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(RetryMiddleware::new(fast_config())))
        .build();
    let cancel = CancellationToken::new();

    let events = run_and_cancel_after_started(&agent, cancel.clone(), started);

    assert_cancelled_without_error(&events);
}

#[test]
fn cancelled_error_event_without_cancel_token_ends_cancelled() {
    for with_retry in [false, true] {
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
            LoomError::cancel(),
        )]]));
        let mut builder = Agent::builder(provider, "m");
        if with_retry {
            builder = builder.middleware(Arc::new(RetryMiddleware::new(fast_config())));
        }
        let agent = builder.build();
        let events: Vec<AgentEvent> = block_on(
            agent
                .start(vec![], "hi", CancellationToken::new())
                .unwrap()
                .0
                .collect(),
        );

        assert_cancelled_without_error(&events);
    }
}

fn request(cancel: CancellationToken) -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel),
        ..Default::default()
    }
}

#[test]
fn retry_forwarding_loop_stops_on_cancel_with_cancelled_error() {
    let provider = Arc::new(CancelAwareProvider::new(Some("partial"), Terminal::End));
    let started = provider.started_channel();
    let cancel = CancellationToken::new();
    let middleware = RetryMiddleware::new(fast_config());
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |req: ModelRequest| {
            let provider = provider.clone();
            Box::pin(async move { provider.stream(req) })
        },
    );
    let req = request(cancel.clone());
    let attempt = req.attempt.clone();
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::new(cancel.clone());
    let ctx = MiddlewareContext::new(&exec, &ctrl, Some(&attempt), MiddlewarePoint::ModelCall, 16);
    let stream = block_on(middleware.model_call(&ctx, req, next));
    let events = block_on(async {
        let collect = stream.collect::<Vec<_>>();
        let canceller = async move {
            started.await.expect("provider stream started");
            cancel.cancel();
        };
        let (events, ()) = futures::future::join(collect, canceller).await;
        events
    });

    assert_eq!(
        events,
        vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "partial".into(),
            },
            ModelEvent::Error(LoomError::cancel()),
        ]
    );
    assert!(
        events.iter().any(
            |event| matches!(event, ModelEvent::Error(err) if err.kind == ErrorKind::Cancelled)
        )
    );
}

#[test]
fn cancel_aborts_stalled_stream_after_context_replaced_and_text_delta() {
    struct ContextReplacedThenStallProvider {
        started: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl ModelProvider for ContextReplacedThenStallProvider {
        fn name(&self) -> &str {
            "context-replaced-stall"
        }

        fn stream(&self, _request: ModelRequest) -> ModelStream {
            let started = self.started.lock().unwrap().take();
            Box::pin(async_stream::stream! {
                yield ModelEvent::ContextReplaced {
                    messages: vec![Message::user("compacted")],
                };
                yield ModelEvent::TextDelta {
                    index: 0,
                    delta: "partial".into(),
                };
                if let Some(tx) = started {
                    let _ = tx.send(());
                }
                futures::future::pending::<()>().await;
            })
        }
    }

    let (started_tx, started_rx) = oneshot::channel();
    let provider = Arc::new(ContextReplacedThenStallProvider {
        started: Mutex::new(Some(started_tx)),
    });
    let agent = Agent::builder(provider, "m").build();
    let cancel = CancellationToken::new();
    let cancel_for_task = cancel.clone();

    let (run, _steer) = agent.start(vec![], "hi", cancel).unwrap();
    let events = block_on(async {
        let collect = run.collect::<Vec<_>>();
        futures::pin_mut!(collect);
        let driver = async move {
            started_rx.await.expect("stream emitted TextDelta");
            cancel_for_task.cancel();
            futures_timer::Delay::new(Duration::from_millis(250)).await;
        };
        futures::pin_mut!(driver);
        match futures::future::select(collect, driver).await {
            futures::future::Either::Left((events, _)) => events,
            futures::future::Either::Right(_) => {
                panic!("stalled stream after ContextReplaced + TextDelta ignored cancellation")
            }
        }
    });

    assert_cancelled_without_error(&events);
}
