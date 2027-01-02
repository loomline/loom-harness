//! Unified around-advice middleware contracts, bounded continuations,
//! post-rewrite revalidation seam, and metadata-only `MiddlewareReport`.

mod context;
mod next;
mod report;
mod run_points;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::json;
use tracing::Instrument;

use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::event::ModelEvent;
use crate::execution::ExecutionControl;
use crate::hooks::ToolCallContext;
use crate::message::{Message, ToolResult};
use crate::observability::SPAN_MIDDLEWARE_CALL;
use crate::prompt::SystemPrompt;
use crate::provider::{ModelRequest, ModelStream};

use context::FrozenExecutionIdentity;
pub use context::{
    MiddlewareContext, MiddlewarePoint, ModelCallRewrite, ModelCallRewriteValidator, StreamMode,
    model_request_gate_digest, sync_model_rewrite_validator,
};
pub use next::{BoxFuture, Next, NextBudget, next_limit_error};
pub use report::{
    DEFAULT_COMPACTION_MAX_NEXT_CALLS, DEFAULT_MODEL_CALL_MAX_NEXT_CALLS,
    DEFAULT_SYSTEM_PROMPT_MAX_NEXT_CALLS, DEFAULT_TOOL_CALL_MAX_NEXT_CALLS, MiddlewareRegistration,
    MiddlewareReport,
};

type ModelCallRunner = Arc<dyn Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync>;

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

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        match next.call(request).await {
            Ok(stream) => stream,
            Err(error) => error_stream(error),
        }
    }

    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        match next.call(call).await {
            Ok(result) => result,
            Err(error) => ToolResult::with_error(error.clone(), error.message),
        }
    }

    async fn compaction(
        &self,
        _ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        next.call(messages).await?
    }

    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        next.call(prompt).await?
    }
}

pub(crate) fn error_stream(error: LoomError) -> ModelStream {
    Box::pin(futures::stream::once(
        async move { ModelEvent::Error(error) },
    ))
}

fn has_gated_field_change(original: &ModelRequest, current: &ModelRequest) -> bool {
    current.model != original.model
        || current.system != original.system
        || current.tools != original.tools
        || current.messages != original.messages
        || current.ephemeral_tail != original.ephemeral_tail
        || current.ephemeral_tail_meta != original.ephemeral_tail_meta
        || current.params != original.params
        || current.prompt_cache_key != original.prompt_cache_key
}

fn execution_control_for_request(request: &ModelRequest) -> ExecutionControl {
    ExecutionControl {
        cancel: request.attempt.cancel.clone(),
        deadline: request.attempt.deadline,
        drain: Default::default(),
        budget: None,
        trace: request.attempt.trace.clone(),
    }
}

fn record_stream_event(report: &Arc<Mutex<MiddlewareReport>>, event: &ModelEvent) {
    if let ModelEvent::Error(err) = event {
        let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
        if err.kind == ErrorKind::Cancelled {
            guard.cancelled = true;
        } else if guard.error.is_none() {
            guard.error = Some(err.clone());
        }
    }
}

fn wrap_model_stream_with_mode(
    mut stream: ModelStream,
    mode: StreamMode,
    report: Arc<Mutex<MiddlewareReport>>,
    called_flag: Arc<AtomicBool>,
    layer_name: String,
    start: Instant,
) -> ModelStream {
    match mode {
        StreamMode::RequiresCompleteResponse => Box::pin(async_stream::stream! {
            let mut buffer = Vec::new();
            while let Some(event) = stream.next().await {
                record_stream_event(&report, &event);
                buffer.push(event);
            }
            let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                guard.buffered = true;
                guard.ttft_cost_ms = Some(
                    guard
                        .ttft_cost_ms
                        .map_or(elapsed_ms, |prev| prev.max(elapsed_ms)),
                );
                if !called_flag.load(Ordering::Acquire) && guard.short_circuited_by.is_none() {
                    guard.short_circuited_by = Some(layer_name);
                }
            }
            for event in buffer {
                yield event;
            }
        }),
        StreamMode::WrapStream => Box::pin(async_stream::stream! {
            let mut recorded_ttft = false;
            while let Some(event) = stream.next().await {
                record_stream_event(&report, &event);
                if !recorded_ttft {
                    recorded_ttft = true;
                    let elapsed_ms =
                        u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                    guard.ttft_cost_ms = Some(
                        guard
                            .ttft_cost_ms
                            .map_or(elapsed_ms, |prev| prev.max(elapsed_ms)),
                    );
                }
                yield event;
            }
            if !called_flag.load(Ordering::Acquire) {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                if guard.short_circuited_by.is_none() {
                    guard.short_circuited_by = Some(layer_name);
                }
            }
        }),
        StreamMode::Passthrough => Box::pin(async_stream::stream! {
            while let Some(event) = stream.next().await {
                record_stream_event(&report, &event);
                yield event;
            }
            if !called_flag.load(Ordering::Acquire) {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                if guard.short_circuited_by.is_none() {
                    guard.short_circuited_by = Some(layer_name);
                }
            }
        }),
    }
}

#[derive(Clone)]
pub(super) struct RegisteredMiddleware {
    pub(super) middleware: Arc<dyn Middleware>,
    pub(super) registration: MiddlewareRegistration,
    pub(super) seq: u64,
}

impl RegisteredMiddleware {
    pub(super) fn max_next_calls(&self, point: MiddlewarePoint, default_limit: Option<u32>) -> u32 {
        self.registration
            .max_next_calls
            .or_else(|| self.middleware.max_next_calls(point))
            .or(default_limit)
            .unwrap_or_else(|| point.default_max_next_calls())
    }

    fn effective_stream_mode(&self) -> StreamMode {
        match self.registration.stream_mode {
            StreamMode::Passthrough => self.middleware.stream_mode(),
            explicit => explicit,
        }
    }
}

fn sort_entries(entries: &mut [RegisteredMiddleware]) {
    entries.sort_by_key(|entry| {
        (
            entry.registration.slot_order,
            entry.registration.stage,
            entry.seq,
        )
    });
}

/// Ordered middleware chain. Entries sort deterministically by
/// `(slot_order, stage, registration_seq)` with the lowest key outermost
/// (enters first and exits last).
#[derive(Clone, Default)]
pub struct MiddlewareRegistry {
    pub(super) middlewares: Vec<RegisteredMiddleware>,
    pub(super) post_validation_middlewares: Vec<RegisteredMiddleware>,
    pub(super) default_max_next_calls: Option<u32>,
    next_seq: u64,
    model_rewrite_validator: Option<ModelCallRewriteValidator>,
    last_reports: Arc<Mutex<BTreeMap<MiddlewarePoint, Arc<Mutex<MiddlewareReport>>>>>,
}

impl MiddlewareRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    pub fn add(&mut self, middleware: Arc<dyn Middleware>) {
        let registration = MiddlewareRegistration::new(middleware.name())
            .with_stream_mode(middleware.stream_mode());
        self.add_registered(middleware, registration);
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
        let seq = self.alloc_seq();
        self.middlewares.push(RegisteredMiddleware {
            middleware,
            registration,
            seq,
        });
        sort_entries(&mut self.middlewares);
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
            .with_point(MiddlewarePoint::ModelCall)
            .with_stream_mode(middleware.stream_mode());
        let seq = self.alloc_seq();
        self.post_validation_middlewares.push(RegisteredMiddleware {
            middleware,
            registration,
            seq,
        });
        sort_entries(&mut self.post_validation_middlewares);
    }

    pub fn with_post_validation(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.add_post_validation(middleware);
        self
    }

    /// Remove every middleware registered with `scope` and return the count
    /// removed.
    pub fn revoke_scope(&mut self, scope: &str) -> usize {
        let before = self.len();
        self.middlewares
            .retain(|entry| entry.registration.scope.as_deref() != Some(scope));
        self.post_validation_middlewares
            .retain(|entry| entry.registration.scope.as_deref() != Some(scope));
        before.saturating_sub(self.len())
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

    pub fn chain_names_for_point(&self, point: MiddlewarePoint) -> Vec<String> {
        let mut names: Vec<String> = self
            .middlewares
            .iter()
            .filter(|entry| entry.registration.point.is_none_or(|p| p == point))
            .map(|entry| entry.registration.name.clone())
            .collect();
        if point == MiddlewarePoint::ModelCall {
            names.extend(
                self.post_validation_middlewares
                    .iter()
                    .map(|entry| entry.registration.name.clone()),
            );
        }
        names
    }

    pub fn has_buffered_model_call(&self) -> bool {
        self.middlewares
            .iter()
            .filter(|entry| {
                entry
                    .registration
                    .point
                    .is_none_or(|p| p == MiddlewarePoint::ModelCall)
            })
            .chain(self.post_validation_middlewares.iter())
            .any(|entry| entry.effective_stream_mode() == StreamMode::RequiresCompleteResponse)
    }

    pub(crate) fn set_last_report_for(
        &self,
        point: MiddlewarePoint,
        report: Arc<Mutex<MiddlewareReport>>,
    ) {
        self.last_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(point, report);
    }

    pub(crate) fn set_last_report(&self, report: Arc<Mutex<MiddlewareReport>>) {
        self.set_last_report_for(MiddlewarePoint::ModelCall, report);
    }

    /// Snapshot of the most recent `model_call` [`MiddlewareReport`] recorded
    /// by this registry, if any.
    pub fn last_report(&self) -> Option<MiddlewareReport> {
        self.last_report_for(MiddlewarePoint::ModelCall)
    }

    /// Snapshot of the most recent [`MiddlewareReport`] recorded for `point`.
    pub fn last_report_for(&self, point: MiddlewarePoint) -> Option<MiddlewareReport> {
        let handle = self
            .last_reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&point)
            .cloned()?;
        let snapshot = handle.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Some(snapshot)
    }

    /// Returns a weak-backed reader for the latest `model_call`
    /// [`MiddlewareReport`] that avoids retaining this registry or any
    /// registered middleware instances.
    pub fn weak_last_report_reader(
        &self,
    ) -> impl Fn() -> Option<MiddlewareReport> + Send + Sync + 'static {
        let weak = Arc::downgrade(&self.last_reports);
        move || {
            weak.upgrade()
                .and_then(|map| {
                    map.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&MiddlewarePoint::ModelCall)
                        .cloned()
                })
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
    /// `StreamMode::RequiresCompleteResponse` buffering, and populating a
    /// shared [`MiddlewareReport`].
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
        let chain = self.chain_names_for_point(MiddlewarePoint::ModelCall);
        let buffered = self.has_buffered_model_call();
        let report = Arc::new(Mutex::new(MiddlewareReport::new(
            MiddlewarePoint::ModelCall,
            chain,
            buffered,
        )));
        self.set_last_report_for(MiddlewarePoint::ModelCall, Arc::clone(&report));
        let report_terminal = Arc::clone(&report);
        let frozen_identity = FrozenExecutionIdentity::from_request(&request);
        let retries_observed = Arc::new(AtomicU32::new(0));
        let retries_for_terminal = Arc::clone(&retries_observed);
        let original =
            (self.model_rewrite_validator.is_some() || gate_approved).then(|| request.clone());
        let validator = self.model_rewrite_validator.clone();
        let terminal = Arc::new(terminal);
        let report_inner = Arc::clone(&report_terminal);
        let mut inner_next: ModelCallRunner = Arc::new(move |req| {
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
            inner_next =
                wrap_model_layer(entry, inner_next, Arc::clone(&report), default_limit, None);
        }

        let mut next: ModelCallRunner = Arc::new(move |req| {
            let report = Arc::clone(&report_terminal);
            let expected_retry_delta = retries_for_terminal.load(Ordering::Acquire);
            if let Err(error) = frozen_identity.verify(&req, expected_retry_delta) {
                let mut guard = report.lock().unwrap_or_else(|e| e.into_inner());
                guard.error = Some(error.clone());
                return Box::pin(async move { error_stream(error) });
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
                        return error_stream(error);
                    }
                }
                inner_next(req).await
            })
        });

        let model_entries: Vec<RegisteredMiddleware> = self
            .middlewares
            .iter()
            .filter(|entry| {
                entry
                    .registration
                    .point
                    .is_none_or(|p| p == MiddlewarePoint::ModelCall)
            })
            .cloned()
            .collect();
        for entry in model_entries.into_iter().rev() {
            next = wrap_model_layer(
                entry,
                next,
                Arc::clone(&report),
                default_limit,
                Some(Arc::clone(&retries_observed)),
            );
        }
        (next(request), report)
    }
}

fn wrap_model_layer(
    entry: RegisteredMiddleware,
    prev: ModelCallRunner,
    report_outer: Arc<Mutex<MiddlewareReport>>,
    default_limit: Option<u32>,
    retries_outer: Option<Arc<AtomicU32>>,
) -> ModelCallRunner {
    let name = entry.registration.name.clone();
    let stream_mode = entry.effective_stream_mode();
    let limit = entry.max_next_calls(MiddlewarePoint::ModelCall, default_limit);
    let middleware = entry.middleware;
    let allows_retry_increment =
        retries_outer.is_some() && middleware.allows_retry_attempt_increment();
    Arc::new(move |req| {
        // Allocate per-entry budget and call tracking per invocation so an
        // outer RetryMiddleware re-entering an inner single-call layer gets a
        // fresh budget on each retry attempt.
        let budget = NextBudget::new(limit);
        let called_flag = Arc::new(AtomicBool::new(false));
        let layer_calls = Arc::new(AtomicU32::new(0));
        let prev_inner = Arc::clone(&prev);
        let retries_layer = retries_outer.clone();
        let layer_name = name.clone();
        let called_for_prev = Arc::clone(&called_flag);
        let mw_next = Next::with_budget(
            MiddlewarePoint::ModelCall,
            name.clone(),
            budget,
            move |req| {
                called_for_prev.store(true, Ordering::Release);
                let attempt_num = layer_calls.fetch_add(1, Ordering::AcqRel) + 1;
                if attempt_num > 1
                    && allows_retry_increment
                    && let Some(counter) = &retries_layer
                {
                    counter.fetch_add(1, Ordering::AcqRel);
                }
                prev_inner(req)
            },
        );
        let middleware = Arc::clone(&middleware);
        let report = Arc::clone(&report_outer);
        Box::pin(async move {
            let start = Instant::now();
            let mw_span = tracing::debug_span!(
                SPAN_MIDDLEWARE_CALL,
                middleware = %layer_name,
                point = "model_call",
            );
            let control = execution_control_for_request(&req);
            let attempt = req.attempt.clone();
            let mw_ctx = MiddlewareContext::new(
                &attempt.execution,
                &control,
                Some(&attempt),
                MiddlewarePoint::ModelCall,
                limit,
            );
            let stream = middleware
                .model_call(&mw_ctx, req, mw_next)
                .instrument(mw_span)
                .await;
            wrap_model_stream_with_mode(stream, stream_mode, report, called_flag, layer_name, start)
        })
    })
}
