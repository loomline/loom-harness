//! Unified around-advice middleware contracts, bounded continuations,
//! post-rewrite revalidation seam, and metadata-only `MiddlewareReport`.

mod context;
mod next;
mod report;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;

use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::ModelEvent;
use crate::hooks::ToolCallContext;
use crate::message::{Message, ToolResult};
use crate::observability::SPAN_MIDDLEWARE_CALL;
use crate::prompt::SystemPrompt;
use crate::provider::{ModelRequest, ModelStream};
use tracing::Instrument;

use context::FrozenExecutionIdentity;
pub use context::{
    MiddlewareContext, MiddlewarePoint, ModelCallRewrite, ModelCallRewriteValidator, StreamMode,
    model_request_gate_digest, sync_model_rewrite_validator,
};
pub use next::{
    BoxFuture, CompactionNext, ModelCallNext, Next, NextBudget, SystemPromptNext, ToolCallNext,
    next_limit_error,
};
pub use report::{
    DEFAULT_COMPACTION_MAX_NEXT_CALLS, DEFAULT_MODEL_CALL_MAX_NEXT_CALLS,
    DEFAULT_SYSTEM_PROMPT_MAX_NEXT_CALLS, DEFAULT_TOOL_CALL_MAX_NEXT_CALLS, MiddlewareRegistration,
    MiddlewareReport,
};

/// Around-advice extension point: middleware wraps a call as an onion layer
/// and may transform inputs, outputs, retry within its `max_next_calls`
/// budget, or short-circuit without calling `next`.
#[async_trait]
pub trait Middleware: Send + Sync {
    /// Human-readable layer name used in `MiddlewareReport` and limit errors.
    fn name(&self) -> &str {
        std::any::type_name::<Self>()
    }

    /// Declared stream handling mode for `model_call`.
    fn stream_mode(&self) -> StreamMode {
        StreamMode::Passthrough
    }

    /// Optional per-point `max_next_calls` override for this middleware.
    fn max_next_calls(&self, _point: MiddlewarePoint) -> Option<u32> {
        None
    }

    /// Whether this middleware is authorized to advance `request.retry_attempt`
    /// and `request.attempt.attempt` across repeated `next` invocations.
    /// Only retry owners such as [`crate::RetryMiddleware`] should return `true`.
    fn allows_retry_attempt_increment(&self) -> bool {
        false
    }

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
}

fn has_gated_field_change(original: &ModelRequest, current: &ModelRequest) -> bool {
    current.model != original.model
        || current.system != original.system
        || current.tools != original.tools
        || current.messages != original.messages
        || current.ephemeral_tail != original.ephemeral_tail
        || current.params != original.params
        || current.prompt_cache_key != original.prompt_cache_key
}

#[derive(Clone)]
struct RegisteredMiddleware {
    middleware: Arc<dyn Middleware>,
    registration: MiddlewareRegistration,
}

impl RegisteredMiddleware {
    fn max_next_calls(&self, point: MiddlewarePoint, default_limit: Option<u32>) -> u32 {
        self.registration
            .max_next_calls
            .or_else(|| self.middleware.max_next_calls(point))
            .or(default_limit)
            .unwrap_or_else(|| point.default_max_next_calls())
    }
}

/// Ordered middleware chain. The first-added middleware is outermost: it
/// enters first and exits last.
#[derive(Clone, Default)]
pub struct MiddlewareRegistry {
    middlewares: Vec<RegisteredMiddleware>,
    post_validation_middlewares: Vec<RegisteredMiddleware>,
    default_max_next_calls: Option<u32>,
    model_rewrite_validator: Option<ModelCallRewriteValidator>,
    last_report: Arc<Mutex<Option<Arc<Mutex<MiddlewareReport>>>>>,
}

impl MiddlewareRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, middleware: Arc<dyn Middleware>) {
        let registration = MiddlewareRegistration::new(middleware.name())
            .with_stream_mode(middleware.stream_mode());
        self.middlewares.push(RegisteredMiddleware {
            middleware,
            registration,
        });
    }

    pub fn with(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.add(middleware);
        self
    }

    pub fn add_registered(
        &mut self,
        middleware: Arc<dyn Middleware>,
        registration: MiddlewareRegistration,
    ) {
        self.middlewares.push(RegisteredMiddleware {
            middleware,
            registration,
        });
    }

    pub fn with_registered(
        mut self,
        middleware: Arc<dyn Middleware>,
        registration: MiddlewareRegistration,
    ) -> Self {
        self.add_registered(middleware, registration);
        self
    }

    /// Register a trusted host `model_call` layer that runs strictly inside
    /// the post-`model.request` rewrite validation boundary (after frozen
    /// execution identity and [`ModelCallRewriteValidator`] pass, right before
    /// `provider.stream`), preventing rejected rewrites from mutating capture
    /// or commit/overflow state.
    pub fn add_post_validation(&mut self, middleware: Arc<dyn Middleware>) {
        let registration = MiddlewareRegistration::new(middleware.name())
            .with_stream_mode(middleware.stream_mode());
        self.post_validation_middlewares.push(RegisteredMiddleware {
            middleware,
            registration,
        });
    }

    pub fn with_post_validation(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.add_post_validation(middleware);
        self
    }

    pub fn with_max_next_calls(mut self, limit: u32) -> Self {
        self.default_max_next_calls = Some(limit);
        self
    }

    /// Install an optional validator invoked when `model_call` middleware
    /// rewrites `model`, `tools`, or `messages` past `model.request` (C3).
    pub fn with_model_rewrite_validator(mut self, validator: ModelCallRewriteValidator) -> Self {
        self.model_rewrite_validator = Some(validator);
        self
    }

    pub fn model_rewrite_validator(&self) -> Option<&ModelCallRewriteValidator> {
        self.model_rewrite_validator.as_ref()
    }

    /// Validate a rewritten `ModelRequest` against frozen execution identity
    /// and any installed rewrite validator when security-relevant fields
    /// (`model`, `tools`, `messages`, `ephemeral_tail`) changed relative to
    /// `original`.
    pub async fn validate_model_rewrite(
        &self,
        original: &ModelRequest,
        current: &ModelRequest,
    ) -> Result<(), LoomError> {
        FrozenExecutionIdentity::from_request(original).verify(current, 0)?;
        let changed = has_gated_field_change(original, current);
        if changed && let Some(validator) = &self.model_rewrite_validator {
            let rewrite = ModelCallRewrite::new(original.clone(), current.clone(), false);
            validator(rewrite).await?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.middlewares.is_empty() && self.post_validation_middlewares.is_empty()
    }

    pub fn len(&self) -> usize {
        self.middlewares.len() + self.post_validation_middlewares.len()
    }

    pub fn chain_names(&self) -> Vec<String> {
        self.middlewares
            .iter()
            .chain(self.post_validation_middlewares.iter())
            .map(|entry| entry.registration.name.clone())
            .collect()
    }

    pub fn has_buffered_model_call(&self) -> bool {
        self.middlewares
            .iter()
            .chain(self.post_validation_middlewares.iter())
            .any(|entry| entry.registration.stream_mode == StreamMode::RequiresCompleteResponse)
    }

    pub(crate) fn set_last_report(&self, report: Arc<Mutex<MiddlewareReport>>) {
        *self.last_report.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
    }

    /// Snapshot of the most recent `model_call` [`MiddlewareReport`] recorded
    /// by this registry, if any.
    pub fn last_report(&self) -> Option<MiddlewareReport> {
        let handle = self
            .last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let snapshot = handle.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Some(snapshot)
    }

    /// Returns a weak-backed reader for the latest [`MiddlewareReport`] that
    /// avoids retaining this registry or any registered middleware instances.
    pub fn weak_last_report_reader(
        &self,
    ) -> impl Fn() -> Option<MiddlewareReport> + Send + Sync + 'static {
        let weak = Arc::downgrade(&self.last_report);
        move || {
            weak.upgrade()
                .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .map(|report| report.lock().unwrap_or_else(|e| e.into_inner()).clone())
        }
    }

    pub fn run_model_call(
        &self,
        request: ModelRequest,
        terminal: impl Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync + 'static,
    ) -> BoxFuture<'static, ModelStream> {
        let (stream_fut, _report) = self.run_model_call_with_report(request, terminal);
        stream_fut
    }

    /// Run the `model_call` middleware onion, enforcing per-layer
    /// `max_next_calls`, frozen execution identity, post-rewrite validation,
    /// and populating a shared [`MiddlewareReport`].
    pub fn run_model_call_with_report(
        &self,
        request: ModelRequest,
        terminal: impl Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync + 'static,
    ) -> (
        BoxFuture<'static, ModelStream>,
        Arc<Mutex<MiddlewareReport>>,
    ) {
        self.run_model_call_with_report_and_gate(request, false, terminal)
    }

    pub(crate) fn run_model_call_with_report_and_gate(
        &self,
        request: ModelRequest,
        gate_approved: bool,
        terminal: impl Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync + 'static,
    ) -> (
        BoxFuture<'static, ModelStream>,
        Arc<Mutex<MiddlewareReport>>,
    ) {
        let chain = self.chain_names();
        let buffered = self.has_buffered_model_call();
        let report = Arc::new(Mutex::new(MiddlewareReport::new(
            MiddlewarePoint::ModelCall,
            chain,
            buffered,
        )));
        let report_terminal = Arc::clone(&report);
        let frozen_identity = FrozenExecutionIdentity::from_request(&request);
        let retries_observed = Arc::new(AtomicU32::new(0));
        let retries_for_terminal = Arc::clone(&retries_observed);
        let original =
            (self.model_rewrite_validator.is_some() || gate_approved).then(|| request.clone());
        let validator = self.model_rewrite_validator.clone();
        let terminal = Arc::new(terminal);
        let report_inner = Arc::clone(&report_terminal);
        let mut inner_next: ModelCallNext = Arc::new(move |req| {
            let report = Arc::clone(&report_inner);
            let call_num = {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                guard.next_calls = guard.next_calls.saturating_add(1);
                guard.next_calls
            };
            let terminal = Arc::clone(&terminal);
            Box::pin(async move {
                let mut inner = terminal(req).await;
                let stream: ModelStream = Box::pin(async_stream::stream! {
                    while let Some(event) = inner.next().await {
                        match &event {
                            ModelEvent::Message(_) => {
                                let mut guard =
                                    report.lock().unwrap_or_else(|e| e.into_inner());
                                guard.adopted_attempt = Some(call_num);
                            }
                            ModelEvent::Error(err) => {
                                let mut guard =
                                    report.lock().unwrap_or_else(|e| e.into_inner());
                                if err.kind == ErrorKind::Cancelled {
                                    guard.cancelled = true;
                                } else {
                                    guard.error = Some(err.clone());
                                }
                            }
                            _ => {}
                        }
                        yield event;
                    }
                });
                stream
            })
        });

        let default_limit = self.default_max_next_calls;
        for entry in self.post_validation_middlewares.clone().into_iter().rev() {
            let prev = inner_next;
            let name = entry.registration.name.clone();
            let limit = entry.max_next_calls(MiddlewarePoint::ModelCall, default_limit);
            let middleware = entry.middleware;
            let report_outer = Arc::clone(&report);
            inner_next = Arc::new(move |req| {
                let budget = NextBudget::new(limit);
                let called_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let prev_inner = Arc::clone(&prev);
                let report_layer = Arc::clone(&report_outer);
                let layer_name = name.clone();
                let called_for_prev = Arc::clone(&called_flag);
                let tracked_prev: ModelCallNext = Arc::new(move |req| {
                    called_for_prev.store(true, std::sync::atomic::Ordering::Release);
                    if let Err(err) = budget.try_acquire(MiddlewarePoint::ModelCall, &layer_name) {
                        let mut guard = report_layer.lock().unwrap_or_else(|e| e.into_inner());
                        guard.error = Some(err.clone());
                        return Box::pin(async move {
                            let stream: ModelStream =
                                Box::pin(futures::stream::once(
                                    async move { ModelEvent::Error(err) },
                                ));
                            stream
                        });
                    }
                    prev_inner(req)
                });
                let middleware = Arc::clone(&middleware);
                let report = Arc::clone(&report_outer);
                let name = name.clone();
                Box::pin(async move {
                    let mw_span = tracing::debug_span!(
                        SPAN_MIDDLEWARE_CALL,
                        middleware = %name,
                        point = "model_call",
                    );
                    let mut stream = middleware
                        .model_call(req, tracked_prev)
                        .instrument(mw_span)
                        .await;
                    let wrapped: ModelStream = Box::pin(async_stream::stream! {
                        while let Some(event) = stream.next().await {
                            yield event;
                        }
                        if !called_flag.load(std::sync::atomic::Ordering::Acquire) {
                            let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.short_circuited_by.is_none() {
                                guard.short_circuited_by = Some(name);
                            }
                        }
                    });
                    wrapped
                })
            });
        }

        let mut next: ModelCallNext = Arc::new(move |req| {
            let report = Arc::clone(&report_terminal);
            let expected_retry_delta = retries_for_terminal.load(Ordering::Acquire);
            if let Err(error) = frozen_identity.verify(&req, expected_retry_delta) {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                guard.error = Some(error.clone());
                return Box::pin(async move {
                    let stream: ModelStream =
                        Box::pin(futures::stream::once(
                            async move { ModelEvent::Error(error) },
                        ));
                    stream
                });
            }
            let rewrite_check = original.as_ref().and_then(|orig| {
                has_gated_field_change(orig, &req)
                    .then(|| ModelCallRewrite::new(orig.clone(), req.clone(), gate_approved))
            });
            let validator = validator.clone();
            let inner_next = Arc::clone(&inner_next);
            let report_stream = Arc::clone(&report);
            Box::pin(async move {
                if let Some(rewrite) = rewrite_check {
                    let validation_result = match &validator {
                        Some(validate) => validate(rewrite).await,
                        None if rewrite.gate_approved => Err(LoomError::new(
                            ErrorKind::Permission,
                            "model_call middleware rewrote request after model.request approval",
                        )
                        .with_retryable(false)
                        .with_phase(ErrorPhase::Middleware)
                        .with_details(json!({
                            "code": "model_rewrite_gate_digest_mismatch",
                            "original_digest": rewrite.original_digest,
                            "current_digest": rewrite.current_digest,
                        }))),
                        None => Ok(()),
                    };
                    if let Err(error) = validation_result {
                        let mut guard = report_stream.lock().unwrap_or_else(|e| e.into_inner());
                        guard.error = Some(error.clone());
                        let stream: ModelStream =
                            Box::pin(futures::stream::once(
                                async move { ModelEvent::Error(error) },
                            ));
                        return stream;
                    }
                }
                inner_next(req).await
            })
        });

        for entry in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            let name = entry.registration.name.clone();
            let limit = entry.max_next_calls(MiddlewarePoint::ModelCall, default_limit);
            let middleware = entry.middleware;
            let allows_retry_increment = middleware.allows_retry_attempt_increment();
            let report_outer = Arc::clone(&report);
            let retries_outer = Arc::clone(&retries_observed);
            next = Arc::new(move |req| {
                // Allocate per-entry budget and call tracking per invocation so
                // an outer RetryMiddleware re-entering an inner single-call
                // layer gets a fresh budget on each retry attempt.
                let budget = NextBudget::new(limit);
                let called_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let prev_inner = Arc::clone(&prev);
                let report_layer = Arc::clone(&report_outer);
                let retries_layer = Arc::clone(&retries_outer);
                let layer_name = name.clone();
                let called_for_prev = Arc::clone(&called_flag);
                let tracked_prev: ModelCallNext = Arc::new(move |req| {
                    called_for_prev.store(true, std::sync::atomic::Ordering::Release);
                    match budget.try_acquire(MiddlewarePoint::ModelCall, &layer_name) {
                        Ok(layer_attempt) => {
                            if layer_attempt > 1 && allows_retry_increment {
                                retries_layer.fetch_add(1, Ordering::AcqRel);
                            }
                        }
                        Err(err) => {
                            let mut guard = report_layer.lock().unwrap_or_else(|e| e.into_inner());
                            guard.error = Some(err.clone());
                            return Box::pin(async move {
                                let stream: ModelStream =
                                    Box::pin(futures::stream::once(async move {
                                        ModelEvent::Error(err)
                                    }));
                                stream
                            });
                        }
                    }
                    prev_inner(req)
                });
                let middleware = Arc::clone(&middleware);
                let report = Arc::clone(&report_outer);
                let name = name.clone();
                Box::pin(async move {
                    let mw_span = tracing::debug_span!(
                        SPAN_MIDDLEWARE_CALL,
                        middleware = %name,
                        point = "model_call",
                    );
                    let mut stream = middleware
                        .model_call(req, tracked_prev)
                        .instrument(mw_span)
                        .await;
                    let wrapped: ModelStream = Box::pin(async_stream::stream! {
                        while let Some(event) = stream.next().await {
                            yield event;
                        }
                        if !called_flag.load(std::sync::atomic::Ordering::Acquire) {
                            let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.short_circuited_by.is_none() {
                                guard.short_circuited_by = Some(name);
                            }
                        }
                    });
                    wrapped
                })
            });
        }
        (next(request), report)
    }

    pub fn run_tool_call(
        &self,
        call: ToolCallContext,
        terminal: impl FnOnce(ToolCallContext) -> BoxFuture<'static, ToolResult> + Send + 'static,
    ) -> BoxFuture<'static, ToolResult> {
        let mut next: ToolCallNext = Box::new(terminal);
        for entry in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            let middleware = entry.middleware;
            let name = entry.registration.name.clone();
            next = Box::new(move |call| {
                let mw_span = tracing::debug_span!(
                    SPAN_MIDDLEWARE_CALL,
                    middleware = %name,
                    point = "tool_call",
                );
                Box::pin(async move { middleware.tool_call(call, prev).instrument(mw_span).await })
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
        for entry in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            let middleware = entry.middleware;
            let name = entry.registration.name.clone();
            next = Box::new(move |messages| {
                let mw_span = tracing::debug_span!(
                    SPAN_MIDDLEWARE_CALL,
                    middleware = %name,
                    point = "compaction",
                );
                Box::pin(async move {
                    middleware
                        .compaction(messages, prev)
                        .instrument(mw_span)
                        .await
                })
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
        for entry in self.middlewares.clone().into_iter().rev() {
            let prev = next;
            let middleware = entry.middleware;
            let name = entry.registration.name.clone();
            next = Box::new(move |prompt| {
                let mw_span = tracing::debug_span!(
                    SPAN_MIDDLEWARE_CALL,
                    middleware = %name,
                    point = "system_prompt",
                );
                Box::pin(async move {
                    middleware
                        .system_prompt(prompt, prev)
                        .instrument(mw_span)
                        .await
                })
            });
        }
        next(prompt)
    }
}
