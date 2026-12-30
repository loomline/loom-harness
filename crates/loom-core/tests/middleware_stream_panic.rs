use std::sync::Arc;

use async_trait::async_trait;
use futures::executor::block_on;
use futures::{StreamExt, stream::BoxStream};

use loom_core::{
    Agent, AgentEvent, CancellationToken, ErrorKind, ErrorPhase, Message, Middleware,
    MiddlewareContext, ModelEvent, ModelProvider, ModelRequest, ModelStream, Next,
};
use loom_testing::ScriptedProvider;

/// Passes through to the scripted provider but wraps the stream so polling the
/// returned stream panics inside middleware-owned code.
struct PanickingStreamMiddleware;

#[async_trait]
impl Middleware for PanickingStreamMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let inner = next.call(request).await.unwrap();
        let _ = inner;
        futures::stream::once(async {
            panic!("middleware stream boom");
            #[allow(unreachable_code)]
            ModelEvent::Message(Message::assistant_text("unreachable"))
        })
        .boxed()
    }
}

#[test]
fn middleware_returned_stream_panic_is_not_attributed_to_provider() {
    let provider: Arc<dyn ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("unused"),
        )]]));
    let agent = Agent::builder(provider, "m")
        .middleware(Arc::new(PanickingStreamMiddleware))
        .build();
    let cancel = CancellationToken::new();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "hi", cancel).unwrap().0.collect());

    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("panic must surface as a terminal error");
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));
    assert!(
        !error.message.contains("model provider"),
        "middleware stream panic must not be blamed on the provider: {}",
        error.message
    );
    assert!(
        error.message.contains("model stream panicked"),
        "unexpected error message: {}",
        error.message
    );
}

// Keep an unused import warning away when BoxStream alias is referenced by
// future extensions of this regression file.
#[allow(dead_code)]
fn _stream_alias(_: BoxStream<'static, ModelEvent>) {}
