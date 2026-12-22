use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;

use crate::error::LoomError;
use crate::hooks::ToolCallContext;
use crate::message::{Message, ToolResult};
use crate::prompt::SystemPrompt;
use crate::provider::{ModelRequest, ModelStream};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Continuation passed to the next layer of the onion. Owned and `'static` so
/// middleware can move it into the future they return. Model calls are
/// repeatable (`Fn` + `Clone` via `Arc`) so middleware can retry, e.g. after
/// compacting the transcript on a context overflow.
pub type ModelCallNext = Arc<dyn Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync>;
pub type ToolCallNext = Box<dyn FnOnce(ToolCallContext) -> BoxFuture<'static, ToolResult> + Send>;
pub type CompactionNext =
    Box<dyn FnOnce(Vec<Message>) -> BoxFuture<'static, Result<String, LoomError>> + Send>;
pub type SystemPromptNext =
    Box<dyn FnOnce(SystemPrompt) -> BoxFuture<'static, Result<SystemPrompt, LoomError>> + Send>;

/// Two-layer extension point: middleware wraps a call as an onion layer and
/// may transform inputs, outputs, or short-circuit without calling `next`.
#[async_trait]
pub trait Middleware: Send + Sync {
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        next(request).await
    }

    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        next(call).await
    }

    async fn compaction(
        &self,
        messages: Vec<Message>,
        next: CompactionNext,
    ) -> Result<String, LoomError> {
        next(messages).await
    }

    async fn system_prompt(
        &self,
        prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        next(prompt).await
    }

    /// Called after the loop emits `AgentEvent::MessageEnd` for an assistant
    /// message and before executing tool calls or starting another model turn.
    /// Returning `Err` emits `AgentEvent::Error` and exits cleanly with
    /// `AgentEndReason::Error` while still running `TurnEnd` and `AgentEnd`.
    async fn after_assistant_message(&self, _message: &Message) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Ordered middleware chain. The first-added middleware is outermost: it
/// enters first and exits last.
#[derive(Clone, Default)]
pub struct MiddlewareRegistry {
    middlewares: Vec<Arc<dyn Middleware>>,
}

impl MiddlewareRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, middleware: Arc<dyn Middleware>) {
        self.middlewares.push(middleware);
    }

    pub fn with(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.add(middleware);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.middlewares.is_empty()
    }

    pub fn len(&self) -> usize {
        self.middlewares.len()
    }

    pub fn run_model_call(
        &self,
        request: ModelRequest,
        terminal: impl Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync + 'static,
    ) -> BoxFuture<'static, ModelStream> {
        let mut next: ModelCallNext = Arc::new(terminal);
        for middleware in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            next = Arc::new(move |request| {
                let prev = prev.clone();
                let middleware = middleware.clone();
                Box::pin(async move { middleware.model_call(request, prev).await })
            });
        }
        next(request)
    }

    pub fn run_tool_call(
        &self,
        call: ToolCallContext,
        terminal: impl FnOnce(ToolCallContext) -> BoxFuture<'static, ToolResult> + Send + 'static,
    ) -> BoxFuture<'static, ToolResult> {
        let mut next: ToolCallNext = Box::new(terminal);
        for middleware in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            next = Box::new(move |call| {
                Box::pin(async move { middleware.tool_call(call, prev).await })
            });
        }
        next(call)
    }

    pub fn run_compaction(
        &self,
        messages: Vec<Message>,
        terminal: impl FnOnce(Vec<Message>) -> BoxFuture<'static, Result<String, LoomError>>
        + Send
        + 'static,
    ) -> BoxFuture<'static, Result<String, LoomError>> {
        let mut next: CompactionNext = Box::new(terminal);
        for middleware in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            next = Box::new(move |messages| {
                Box::pin(async move { middleware.compaction(messages, prev).await })
            });
        }
        next(messages)
    }

    pub fn run_system_prompt(
        &self,
        prompt: SystemPrompt,
        terminal: impl FnOnce(SystemPrompt) -> BoxFuture<'static, SystemPrompt> + Send + 'static,
    ) -> BoxFuture<'static, Result<SystemPrompt, LoomError>> {
        let mut next: SystemPromptNext =
            Box::new(move |prompt| Box::pin(async move { Ok(terminal(prompt).await) }));
        for middleware in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            next = Box::new(move |prompt| {
                Box::pin(async move { middleware.system_prompt(prompt, prev).await })
            });
        }
        next(prompt)
    }

    pub async fn run_after_assistant_message(&self, message: &Message) -> Result<(), LoomError> {
        for middleware in &self.middlewares {
            middleware.after_assistant_message(message).await?;
        }
        Ok(())
    }
}
