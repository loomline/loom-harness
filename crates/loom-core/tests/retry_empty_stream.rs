use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, Middleware, ModelCallNext, ModelEvent,
    ModelRequest, RetryConfig, RetryMiddleware, RetryOutcome,
};

fn request() -> ModelRequest {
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

fn make_next(responses: Vec<Vec<ModelEvent>>) -> (ModelCallNext, Arc<AtomicUsize>) {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let next: ModelCallNext = Arc::new(move |_req: ModelRequest| {
        calls_clone.fetch_add(1, Ordering::SeqCst);
        let events = queue.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(async move { futures::stream::iter(events).boxed() })
    });
    (next, calls)
}

fn fast_config(max_retries: u32) -> RetryConfig {
    RetryConfig::new(
        max_retries,
        Duration::from_millis(1),
        Duration::from_millis(10),
    )
    .with_jitter(false)
}

fn run_middleware(
    middleware: &RetryMiddleware,
    request: ModelRequest,
    next: ModelCallNext,
) -> Vec<ModelEvent> {
    block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect().await
    })
}

#[test]
fn retried_empty_stream_yields_structured_terminal_error() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let (next, calls) = make_next(vec![
        vec![ModelEvent::Error(LoomError::provider("transient"))],
        vec![],
    ]);
    let events = run_middleware(&middleware, request(), next);

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(matches!(
        events.first(),
        Some(ModelEvent::RetryStart { attempt: 1, .. })
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        ModelEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Exhausted
        }
    )));
    let error = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Error(error) => Some(error.clone()),
            _ => None,
        })
        .expect("retried empty stream must surface a terminal error");
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.message, "model stream ended without events");
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Error(error)),
        "terminal error must be the last event"
    );
}

#[test]
fn initial_empty_stream_behavior_is_unchanged() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let (next, calls) = make_next(vec![vec![]]);
    let events = run_middleware(&middleware, request(), next);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(events.is_empty(), "got {events:?}");
}
