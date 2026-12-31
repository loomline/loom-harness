//! Prompt and final-request capture middlewares used by `RuntimeSession` to
//! record accurate `EntryKind::PromptSnapshot` entries after turns.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures::Stream;
use loom_core::{
    LoomError, Middleware, MiddlewareContext, ModelEvent, ModelRequest, ModelStream, Next,
    PromptSection, SystemPrompt,
};

#[derive(Clone, Default)]
pub(crate) struct PromptCapture {
    state: Arc<Mutex<PromptCaptureState>>,
}

#[derive(Default)]
struct PromptCaptureState {
    system_prompt: Option<SystemPrompt>,
    request_system: Option<Option<String>>,
    request_tools: Option<Vec<String>>,
}

pub(crate) struct CapturedPrompt {
    pub(crate) prompt: String,
    pub(crate) sections: Vec<PromptSection>,
    pub(crate) tools: Option<Vec<String>>,
}

impl PromptCapture {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *state = PromptCaptureState::default();
    }

    fn set_system_prompt(&self, prompt: SystemPrompt) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.system_prompt = Some(prompt);
    }

    fn set_request(&self, system: Option<String>, tools: Vec<String>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.request_system = Some(system);
        state.request_tools = Some(tools);
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test(&self, prompt: SystemPrompt) {
        self.set_system_prompt(prompt);
    }

    pub(crate) fn snapshot(&self) -> Option<CapturedPrompt> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let system_prompt = state.system_prompt.clone()?;
        let prompt = match &state.request_system {
            Some(Some(system)) => system.clone(),
            Some(None) => String::new(),
            None => system_prompt.render(),
        };
        Some(CapturedPrompt {
            prompt,
            sections: system_prompt.sections,
            tools: state.request_tools.clone(),
        })
    }
}

/// Outermost middleware: captures the prompt after all `on_system_prompt`
/// hooks and inner system-prompt middleware have run.
pub(crate) struct SystemPromptCaptureMiddleware {
    capture: PromptCapture,
}

impl SystemPromptCaptureMiddleware {
    pub(crate) fn new(capture: PromptCapture) -> Self {
        Self { capture }
    }
}

#[async_trait]
impl Middleware for SystemPromptCaptureMiddleware {
    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        let prompt = next.call(prompt).await??;
        self.capture.set_system_prompt(prompt.clone());
        Ok(prompt)
    }
}

/// Innermost middleware: captures the final request right before the provider
/// call.
pub(crate) struct ModelRequestCaptureMiddleware {
    capture: PromptCapture,
}

impl ModelRequestCaptureMiddleware {
    pub(crate) fn new(capture: PromptCapture) -> Self {
        Self { capture }
    }
}

#[async_trait]
impl Middleware for ModelRequestCaptureMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let system = request.system.clone();
        let tools: Vec<String> = request.tools.iter().map(|tool| tool.name.clone()).collect();
        let capture = self.capture.clone();
        let inner = match next.call(request).await {
            Ok(stream) => stream,
            Err(error) => {
                return Box::pin(futures::stream::once(
                    async move { ModelEvent::Error(error) },
                ));
            }
        };
        Box::pin(CaptureOnAcceptStream {
            inner,
            capture,
            pending: Some((system, tools)),
        })
    }
}

struct CaptureOnAcceptStream {
    inner: ModelStream,
    capture: PromptCapture,
    pending: Option<(Option<String>, Vec<String>)>,
}

fn is_provider_acceptance_event(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::TextDelta { .. }
            | ModelEvent::ThinkingDelta { .. }
            | ModelEvent::SignatureDelta { .. }
            | ModelEvent::ToolCallStart { .. }
            | ModelEvent::ToolCallArgsDelta { .. }
            | ModelEvent::BlockEnd { .. }
            | ModelEvent::Message(_)
    )
}

impl Stream for CaptureOnAcceptStream {
    type Item = ModelEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(event)) => {
                if is_provider_acceptance_event(&event)
                    && let Some((system, tools)) = this.pending.take()
                {
                    this.capture.set_request(system, tools);
                }
                Poll::Ready(Some(event))
            }
            Poll::Ready(None) => Poll::Ready(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use loom_core::{CompactionOutcome, CompactionTrigger, Message, RetryOutcome};

    use super::*;

    #[tokio::test]
    async fn capture_on_accept_ignores_metadata_events_and_latches_on_acceptance() {
        let capture = PromptCapture::new();
        capture.set_system_prompt(SystemPrompt {
            sections: vec![PromptSection::new("role", "Role", "base")],
        });

        let metadata_only = ModelRequestCaptureMiddleware::new(capture.clone());
        let reject_req = ModelRequest {
            system: Some("REJECTED".to_string()),
            ..Default::default()
        };
        let next_meta = Next::new(loom_core::MiddlewarePoint::ModelCall, "test", 1, |_| {
            Box::pin(async {
                Box::pin(futures::stream::iter(vec![
                    ModelEvent::RetryStart {
                        attempt: 1,
                        delay_ms: 1,
                        reason: LoomError::provider("retry"),
                    },
                    ModelEvent::RetryEnd {
                        attempt: 1,
                        outcome: RetryOutcome::Exhausted,
                    },
                    ModelEvent::CompactionStart {
                        trigger: CompactionTrigger::Manual,
                    },
                    ModelEvent::CompactionEnd {
                        trigger: CompactionTrigger::Manual,
                        outcome: CompactionOutcome::Skipped,
                        error: None,
                    },
                    ModelEvent::ContextReplaced {
                        messages: Vec::new(),
                    },
                    ModelEvent::Error(LoomError::provider("boom")),
                ])) as ModelStream
            })
        });
        let exec = loom_core::ExecutionRef::new("t", "a", "i");
        let ctrl = loom_core::ExecutionControl::default();
        let ctx = loom_core::MiddlewareContext::new(
            &exec,
            &ctrl,
            None,
            loom_core::MiddlewarePoint::ModelCall,
            1,
        );
        let _: Vec<_> = metadata_only
            .model_call(&ctx, reject_req, next_meta)
            .await
            .collect()
            .await;
        assert_eq!(
            capture.snapshot().unwrap().prompt,
            "# Role\nbase",
            "metadata and error events must not latch request capture"
        );

        let accepted_req = ModelRequest {
            system: Some("ACCEPTED".to_string()),
            ..Default::default()
        };
        let next_ok = Next::new(loom_core::MiddlewarePoint::ModelCall, "test", 1, |_| {
            Box::pin(async {
                Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                    Message::assistant_text("ok"),
                )])) as ModelStream
            })
        });
        let _: Vec<_> = metadata_only
            .model_call(&ctx, accepted_req, next_ok)
            .await
            .collect()
            .await;
        assert_eq!(capture.snapshot().unwrap().prompt, "ACCEPTED");
    }
}
