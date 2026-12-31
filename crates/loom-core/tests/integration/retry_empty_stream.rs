use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    CancellationToken, ErrorKind, ExecutionControl, ExecutionRef, LoomError, Message, Middleware,
    MiddlewareContext, MiddlewarePoint, ModelEvent, ModelRequest, ModelStream, Next, RetryConfig,
    RetryMiddleware, RetryOutcome, retry_with_backoff,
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

fn make_next(
    responses: Vec<Vec<ModelEvent>>,
) -> (Next<ModelRequest, ModelStream>, Arc<AtomicUsize>) {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            let events = queue.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(async move { futures::stream::iter(events).boxed() })
        },
    );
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
    next: Next<ModelRequest, ModelStream>,
) -> Vec<ModelEvent> {
    let attempt = request.attempt.clone();
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::new(attempt.cancel.clone());
    let ctx = MiddlewareContext::new(&exec, &ctrl, Some(&attempt), MiddlewarePoint::ModelCall, 16);
    block_on(async {
        let stream = middleware.model_call(&ctx, request, next).await;
        stream.collect().await
    })
}

#[test]
fn retried_empty_stream_yields_structured_terminal_error() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let (next, calls) = make_next(vec![
        vec![ModelEvent::Error(LoomError::provider("transient"))],
        vec![],
        vec![],
    ]);
    let events = run_middleware(&middleware, request(), next);

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(matches!(
        events.first(),
        Some(ModelEvent::RetryStart { attempt: 1, .. })
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        ModelEvent::RetryEnd {
            attempt: 2,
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
    assert_eq!(error.attempts, Some(3));
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Error(error)),
        "terminal error must be the last event"
    );
}

#[test]
fn initial_empty_stream_retries_and_records_attempts() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let (next, calls) = make_next(vec![vec![], vec![], vec![]]);
    let events = run_middleware(&middleware, request(), next);

    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(matches!(
        events.first(),
        Some(ModelEvent::RetryStart { attempt: 1, .. })
    ));
    let error = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Error(error) => Some(error.clone()),
            _ => None,
        })
        .expect("exhausted initial empty stream must emit terminal error");
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.attempts, Some(3));
}

#[test]
fn initial_context_replaced_with_eof_exits_without_retry() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let compacted = vec![Message::user("compacted")];
    let (next, calls) = make_next(vec![vec![ModelEvent::ContextReplaced {
        messages: compacted.clone(),
    }]]);
    let events = run_middleware(&middleware, request(), next);

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        events,
        vec![ModelEvent::ContextReplaced {
            messages: compacted
        }]
    );
}

#[test]
fn cancel_racing_leading_retryable_error_attaches_redacted_interrupted_error() {
    let middleware = RetryMiddleware::new(fast_config(2));
    let cancel = CancellationToken::new();
    let cancel_for_next = cancel.clone();
    let next = Next::new(
        MiddlewarePoint::ModelCall,
        "retry",
        16,
        move |_req: ModelRequest| {
            let cancel_for_stream = cancel_for_next.clone();
            Box::pin(async move {
                cancel_for_stream.cancel();
                let err = LoomError::new(
                ErrorKind::RateLimit,
                "upstream failed with https://alice:s3cr3t@example.com/api key=AKIAIOSFODNN7EXAMPLE",
            )
            .with_provider_code("rate_limit_exceeded")
            .with_request_id("req_abc123")
            .with_retryable(true);
                futures::stream::iter(vec![ModelEvent::Error(err)]).boxed()
            })
        },
    );
    let mut req = request();
    req.attempt = loom_core::ModelAttemptContext::from_cancel(cancel);

    let events = run_middleware(&middleware, req, next);
    assert_eq!(events.len(), 1);
    let ModelEvent::Error(err) = &events[0] else {
        panic!("expected Error, got {events:?}");
    };
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert_eq!(err.attempts, Some(1));
    let interrupted = err
        .details
        .as_ref()
        .and_then(|d| d.get("interrupted_error"))
        .expect("interrupted_error summary must be attached");
    assert_eq!(interrupted["kind"], "rate_limit");
    assert_eq!(interrupted["provider_code"], "rate_limit_exceeded");
    assert_eq!(interrupted["request_id"], "req_abc123");
    let msg = interrupted["message"].as_str().expect("message string");
    assert!(!msg.contains("s3cr3t"), "leaked password: {msg}");
    assert!(!msg.contains("AKIAIOSFODNN7EXAMPLE"), "leaked AKIA: {msg}");
    assert!(
        msg.contains("[REDACTED]"),
        "missing redaction marker: {msg}"
    );
}

#[test]
fn retry_with_backoff_retries_transient_stops_on_non_retryable_and_tracks_attempts() {
    let cancel = CancellationToken::new();
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen);
    let ok = block_on(retry_with_backoff(
        &fast_config(3),
        &cancel,
        move |attempt| {
            let seen = Arc::clone(&seen_clone);
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    Err(LoomError::provider("transient"))
                } else {
                    Ok("ok")
                }
            }
        },
    ));
    assert_eq!(ok.unwrap(), "ok");
    assert_eq!(seen.load(Ordering::SeqCst), 3);

    let err = block_on(retry_with_backoff(
        &fast_config(3),
        &cancel,
        |_attempt| async { Err::<(), _>(LoomError::new(ErrorKind::Auth, "bad key")) },
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth);
    assert_eq!(err.attempts, Some(1));
}
