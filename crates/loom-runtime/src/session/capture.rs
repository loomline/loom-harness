//! Prompt and final-request capture middlewares used by `RuntimeSession` to
//! record accurate `EntryKind::PromptSnapshot` entries after turns.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures::Stream;
use loom_core::{
    LoomError, Middleware, ModelCallNext, ModelEvent, ModelRequest, ModelStream, PromptSection,
    SystemPrompt, SystemPromptNext,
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
        prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        let prompt = next(prompt).await?;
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
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        let system = request.system.clone();
        let tools: Vec<String> = request.tools.iter().map(|tool| tool.name.clone()).collect();
        let capture = self.capture.clone();
        let inner = next(request).await;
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

impl Stream for CaptureOnAcceptStream {
    type Item = ModelEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(event)) => {
                if !matches!(event, ModelEvent::Error(_))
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
