use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    CancellationToken, CompactionTrigger, ContentBlock, LoomError, Message, Middleware,
    ModelCallNext, ModelEvent, ModelRequest,
};

struct RecordingHandler {
    seen: Mutex<Option<CancellationToken>>,
}

#[async_trait]
impl CompactionHandler for RecordingHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        panic!("middleware must call the cancellation-aware method");
    }

    async fn compact_with_cancel(
        &self,
        _trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        *self.seen.lock().unwrap() = Some(cancel.clone());
        Ok(None)
    }
}

#[test]
fn middleware_forwards_request_cancel_token_to_handler() {
    let handler = Arc::new(RecordingHandler {
        seen: Mutex::new(None),
    });
    let middleware = CompactionMiddleware::new(handler.clone());
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        let events = vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::text("ok"),
        ]))];
        Box::pin(async move { futures::stream::iter(events).boxed() })
    });

    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_)))
    );
    let seen = handler
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("handler called");
    assert!(!seen.is_cancelled());
    cancel.cancel();
    assert!(
        seen.is_cancelled(),
        "handler must receive the request's cancellation token"
    );
}

struct CancellingHandler;

#[async_trait]
impl CompactionHandler for CancellingHandler {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        Err(LoomError::cancel())
    }

    async fn compact_with_cancel(
        &self,
        _trigger: CompactionTrigger,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        cancel.cancel();
        Err(LoomError::cancel())
    }
}

#[test]
fn proactive_compaction_cancellation_stops_before_provider_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let middleware = CompactionMiddleware::new(Arc::new(CancellingHandler));
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_next = calls.clone();
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        calls_for_next.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            futures::stream::iter(vec![ModelEvent::Message(Message::assistant(vec![
                ContentBlock::text("should not run"),
            ]))])
            .boxed()
        })
    });
    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "cancelled proactive compaction must not call the provider"
    );
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.kind == loom_core::ErrorKind::Cancelled),
        "expected cancellation error, got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_)))
    );
}

#[test]
fn overflow_compaction_cancellation_reports_cancelled_not_overflow() {
    use loom_core::ErrorKind;

    let middleware =
        CompactionMiddleware::new(Arc::new(CancellingHandler)).with_check_before_call(false);
    let cancel = CancellationToken::new();
    let request = ModelRequest {
        model: "m".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(cancel.clone()),
        ..Default::default()
    };
    let next: ModelCallNext = Arc::new(move |_request: ModelRequest| {
        Box::pin(async move {
            futures::stream::iter(vec![ModelEvent::Error(LoomError::context_overflow(
                "too long",
            ))])
            .boxed()
        })
    });
    let events = block_on(async {
        let stream = middleware.model_call(request, next).await;
        stream.collect::<Vec<_>>().await
    });
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.kind == ErrorKind::Cancelled),
        "expected cancellation error, got {events:?}"
    );
}
