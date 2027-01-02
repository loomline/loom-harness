//! Compaction middleware and provider-agnostic token estimates.

pub mod budget;

pub use budget::{
    ContextBudget, DEFAULT_MICROCOMPACT_RATIO, DEFAULT_RESERVE_RATIO, DEFAULT_S3_MAX_TOKENS,
    DEFAULT_S3_RETRIEVAL_MAX_TOKENS, DEFAULT_SAFETY_MARGIN_TOKENS,
};

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;

use loom_core::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::event::{CompactionOutcome, CompactionTrigger, ModelEvent};
use loom_core::hooks::{HookEvent, HookRegistry, Verdict};
use loom_core::message::{ContentBlock, MediaKind, Message};
use loom_core::middleware::{Middleware, MiddlewareContext, Next};
use loom_core::provider::{ModelRequest, ModelStream};

/// Flat token estimates for media blocks: providers bill images/audio/video as
/// fixed per-item budgets regardless of encoded byte size, so a raw chars/4
/// estimate would explode on a base64 payload.
pub const IMAGE_TOKEN_ESTIMATE: usize = 1200;
pub const AUDIO_TOKEN_ESTIMATE: usize = 2000;
pub const VIDEO_TOKEN_ESTIMATE: usize = 4000;
pub const FILE_TOKEN_ESTIMATE: usize = 1000;

/// Characters per estimated token, shared by the text estimator and media
/// token constants conversion.
pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

pub fn media_token_estimate(kind: &MediaKind) -> usize {
    match kind {
        MediaKind::Image => IMAGE_TOKEN_ESTIMATE,
        MediaKind::Audio => AUDIO_TOKEN_ESTIMATE,
        MediaKind::Video => VIDEO_TOKEN_ESTIMATE,
        MediaKind::File => FILE_TOKEN_ESTIMATE,
    }
}

/// Parameter object for [`CompactionHandler::compact`].
#[derive(Debug, Clone)]
pub struct CompactionRequest<'a> {
    pub trigger: CompactionTrigger,
    pub instructions: Option<&'a str>,
    pub cancel: &'a CancellationToken,
}

impl<'a> CompactionRequest<'a> {
    pub fn new(trigger: CompactionTrigger, cancel: &'a CancellationToken) -> Self {
        Self {
            trigger,
            instructions: None,
            cancel,
        }
    }

    pub fn with_instructions(mut self, instructions: Option<&'a str>) -> Self {
        self.instructions = instructions;
        self
    }
}

/// App-supplied compaction strategy. Returns replacement messages when
/// compaction occurred, or `None` when there is nothing to compact.
#[async_trait]
pub trait CompactionHandler: Send + Sync {
    async fn compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError>;

    /// Synchronous pre-check for whether a proactive threshold compaction
    /// should run for `estimated_tokens`.
    ///
    /// Returns `true` by default so custom handlers keep their existing
    /// behavior. Session-backed handlers may return `false` when below
    /// threshold so [`CompactionMiddleware`] skips emitting noisy
    /// `CompactionStart`/`CompactionEnd(Skipped)` events and running
    /// `compact.before` hooks on ordinary turns.
    fn should_compact_threshold(&self, _estimated_tokens: usize) -> bool {
        true
    }
}

/// Pluggable request token estimator used by `CompactionMiddleware`'s
/// proactive threshold check. Implementations stay synchronous and dependency
/// light; apps may inject a model-aware counter.
pub trait TokenEstimator: Send + Sync {
    fn estimate_request_tokens(&self, request: &ModelRequest) -> usize;
}

/// Default estimator: deterministic chars/4 plus flat media budgets.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicTokenEstimator;

impl TokenEstimator for HeuristicTokenEstimator {
    fn estimate_request_tokens(&self, request: &ModelRequest) -> usize {
        estimate_request_tokens(request)
    }
}

/// Rough chars/4 token estimate. Deterministic and provider-agnostic: good
/// enough to decide when to try compaction before a call.
pub fn estimate_request_tokens(request: &ModelRequest) -> usize {
    let mut chars = request.system.as_deref().map_or(0, |s| s.chars().count());
    for message in request.all_messages() {
        chars = chars.saturating_add(estimate_blocks_chars(&message.content));
    }
    // Tool schemas are sent with every request and can dominate large
    // toolkits; count them in the prompt budget as well.
    for tool in &request.tools {
        chars = chars.saturating_add(
            tool.name.chars().count()
                + tool.description.chars().count()
                + tool.parameters.to_string().chars().count(),
        );
    }
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

/// Deterministic chars/4 plus flat media token estimate for a single message.
pub fn estimate_message_tokens(message: &Message) -> usize {
    estimate_blocks_chars(&message.content).div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

/// Deterministic chars/4 plus flat media token estimate for a slice of
/// messages.
pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    let chars = messages.iter().fold(0usize, |acc, msg| {
        acc.saturating_add(estimate_blocks_chars(&msg.content))
    });
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

/// Deterministic chars/4 plus flat media token estimate for content blocks.
pub fn estimate_content_tokens(blocks: &[ContentBlock]) -> usize {
    estimate_blocks_chars(blocks).div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

fn estimate_blocks_chars(blocks: &[ContentBlock]) -> usize {
    blocks.iter().fold(0usize, |acc, block| {
        let block_chars = match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => name.chars().count() + arguments.to_string().chars().count(),
            ContentBlock::ToolResult { content, .. } => estimate_blocks_chars(content),
            // Media payloads are base64 and wildly overstate token usage; use a
            // flat per-kind token budget instead of counting encoded chars.
            ContentBlock::Media { kind, .. } => {
                media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            }
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                kind.chars().count() + data.to_string().chars().count()
            }
        };
        acc.saturating_add(block_chars)
    })
}

/// Evaluate `compact.before` (`Gate`, `FailClosed`).
///
/// Returns `Ok(true)` when compaction may proceed, or `Ok(false)` when a hook
/// vetoes compaction cleanly via `Verdict::Deny` or `Verdict::Ask`.
pub async fn run_compact_before(
    hooks: &HookRegistry,
    messages: &[Message],
    cancel: &CancellationToken,
) -> Result<bool, LoomError> {
    let ctx = loom_core::ReadonlyContext::from_cancel(cancel.clone());
    match hooks.compact_before(&ctx, messages).await? {
        Verdict::Continue => Ok(true),
        Verdict::Deny { .. } | Verdict::Ask { .. } => Ok(false),
    }
}

/// Resolve a compaction summary through `compact.summary` (`Claim`, `FailOpen`,
/// quarantine-eligible), falling back to `default_summarizer` when no hook
/// claims it or when a hook fails/times out, without emitting `compact.after`
/// or `compact.failed` notifications.
///
/// Callers that already emit `compact.after` / `compact.failed` around the
/// full commit boundary (such as [`CompactionMiddleware`] or manual session
/// compaction) use this helper so notifications fire exactly once.
pub async fn resolve_compact_summary_with_fallback<F, Fut>(
    hooks: &HookRegistry,
    messages: &[Message],
    cancel: &CancellationToken,
    default_summarizer: F,
) -> Result<String, LoomError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<String, LoomError>>,
{
    let ctx = loom_core::ReadonlyContext::from_cancel(cancel.clone());
    match hooks.compact_summary(&ctx, messages).await? {
        Some(claimed) => Ok(claimed),
        None => default_summarizer().await,
    }
}

/// Resolve a compaction summary through `compact.summary` (`Claim`, `FailOpen`,
/// quarantine-eligible), falling back to `default_summarizer` when no hook
/// claims it or when a hook fails/times out. Emits `compact.after` or
/// `compact.failed` notifications.
pub async fn run_compact_summary_with_fallback<F, Fut>(
    hooks: &HookRegistry,
    messages: &[Message],
    cancel: &CancellationToken,
    default_summarizer: F,
) -> Result<String, LoomError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<String, LoomError>>,
{
    let notify_ctx = loom_core::ReadonlyContext::default();
    let summary =
        match resolve_compact_summary_with_fallback(hooks, messages, cancel, default_summarizer)
            .await
        {
            Ok(text) => text,
            Err(error) => {
                let _ = hooks
                    .emit(
                        &notify_ctx,
                        &HookEvent::CompactFailed {
                            error: error.message.clone(),
                        },
                    )
                    .await;
                return Err(error);
            }
        };
    let _ = hooks
        .emit(
            &notify_ctx,
            &HookEvent::CompactAfter {
                summary_len: summary.len(),
            },
        )
        .await;
    Ok(summary)
}

fn messages_summary_len(messages: &[Message]) -> usize {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .map(|block| match block {
            ContentBlock::Text { text } => text.len(),
            _ => 0,
        })
        .sum()
}

/// Middleware that proactively compacts on a token estimate and recovers from
/// provider context-overflow errors by compacting and retrying the call.
pub struct CompactionMiddleware {
    handler: Arc<dyn CompactionHandler>,
    max_overflow_retries: usize,
    check_before_call: bool,
    estimator: Arc<dyn TokenEstimator>,
    hooks: Option<HookRegistry>,
}

impl CompactionMiddleware {
    pub fn new(handler: Arc<dyn CompactionHandler>) -> Self {
        Self {
            handler,
            max_overflow_retries: 1,
            check_before_call: true,
            estimator: Arc::new(HeuristicTokenEstimator),
            hooks: None,
        }
    }

    pub fn with_max_overflow_retries(mut self, retries: usize) -> Self {
        self.max_overflow_retries = retries;
        self
    }

    pub fn with_check_before_call(mut self, check: bool) -> Self {
        self.check_before_call = check;
        self
    }

    /// Replace the proactive token estimator; defaults to the chars/4 heuristic.
    pub fn with_estimator(mut self, estimator: Arc<dyn TokenEstimator>) -> Self {
        self.estimator = estimator;
        self
    }

    /// Attach a [`HookRegistry`] so `compact.before`, `compact.after`, and
    /// `compact.failed` fire around compaction triggers.
    pub fn with_hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = Some(hooks);
        self
    }

    pub fn max_overflow_retries(&self) -> usize {
        self.max_overflow_retries
    }

    pub fn check_before_call(&self) -> bool {
        self.check_before_call
    }
}

fn is_lifecycle_metadata(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::RetryStart { .. }
            | ModelEvent::RetryEnd { .. }
            | ModelEvent::CompactionStart { .. }
            | ModelEvent::CompactionEnd { .. }
            | ModelEvent::ContextReplaced { .. }
    )
}

#[async_trait]
impl Middleware for CompactionMiddleware {
    fn name(&self) -> &str {
        "compaction"
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let handler = self.handler.clone();
        let max_retries = self.max_overflow_retries;
        let check_before_call = self.check_before_call;
        let estimator = self.estimator.clone();
        let hooks = self.hooks.clone();
        let cancel = request.attempt.cancel.clone();

        Box::pin(
            async_stream::stream! {
                // Only run the proactive threshold check on the initial physical
                // attempt of a turn; re-projected attempts after compaction and
                // transient retry attempts driven by an outer RetryMiddleware
                // skip straight to the model call (with overflow recovery still
                // active).
                if check_before_call
                    && request.reprojection_attempt == 0
                    && request.retry_attempt == 0
                {
                    let estimated_tokens = estimator.estimate_request_tokens(&request);
                    if handler.should_compact_threshold(estimated_tokens) {
                    let trigger = CompactionTrigger::Threshold { estimated_tokens };
                    yield ModelEvent::CompactionStart { trigger: trigger.clone() };
                    let allowed = if let Some(ref hooks) = hooks {
                        match run_compact_before(hooks, &request.messages, &cancel).await {
                            Ok(allowed) => Some(allowed),
                            Err(e) => {
                                let cancelled =
                                    cancel.is_cancelled() || e.kind == ErrorKind::Cancelled;
                                let hook_ctx = loom_core::ReadonlyContext::default();
                                let _ = hooks
                                    .emit(
                                        &hook_ctx,
                                        &HookEvent::CompactFailed {
                                            error: e.message.clone(),
                                        },
                                    )
                                    .await;
                                yield ModelEvent::CompactionEnd {
                                    trigger: trigger.clone(),
                                    outcome: CompactionOutcome::Failed,
                                    error: Some(e),
                                };
                                if cancelled {
                                    yield ModelEvent::Error(LoomError::cancel());
                                    return;
                                }
                                None
                            }
                        }
                    } else {
                        Some(true)
                    };
                    match allowed {
                        None => {}
                        Some(false) => {
                            yield ModelEvent::CompactionEnd {
                                trigger,
                                outcome: CompactionOutcome::Skipped,
                                error: None,
                            };
                        }
                        Some(true) => {
                            // A failing proactive check must not block the call: the
                            // provider overflow path is the safety net.
                            match handler.compact(CompactionRequest::new(trigger.clone(), &cancel)).await {
                                Ok(Some(messages)) => {
                                    let summary_len = messages_summary_len(&messages);
                                    yield ModelEvent::CompactionEnd {
                                        trigger,
                                        outcome: CompactionOutcome::Compacted,
                                        error: None,
                                    };
                                    // Yield `ContextReplaced` synchronously before
                                    // awaiting async `CompactAfter` hooks so outer
                                    // middleware (`RetryMiddleware`) and `Agent`
                                    // observe the committed compaction and finish
                                    // draining `CompactAfter` even on post-commit
                                    // cancellation.
                                    yield ModelEvent::ContextReplaced { messages };
                                    if let Some(ref hooks) = hooks {
                                        let hook_ctx = loom_core::ReadonlyContext::default();
                                        let _ = hooks
                                            .emit(&hook_ctx, &HookEvent::CompactAfter { summary_len })
                                            .await;
                                    }
                                    if cancel.is_cancelled() {
                                        yield ModelEvent::Error(LoomError::cancel());
                                    }
                                    return;
                                }
                                Ok(None) => {
                                    yield ModelEvent::CompactionEnd {
                                        trigger,
                                        outcome: CompactionOutcome::Skipped,
                                        error: None,
                                    };
                                }
                                Err(e) => {
                                    let cancelled =
                                        cancel.is_cancelled() || e.kind == ErrorKind::Cancelled;
                                    if let Some(ref hooks) = hooks {
                                        let hook_ctx = loom_core::ReadonlyContext::default();
                                        let _ = hooks
                                            .emit(
                                                &hook_ctx,
                                                &HookEvent::CompactFailed {
                                                    error: e.message.clone(),
                                                },
                                            )
                                            .await;
                                    }
                                    yield ModelEvent::CompactionEnd {
                                        trigger,
                                        outcome: CompactionOutcome::Failed,
                                        error: Some(e),
                                    };
                                    if cancelled {
                                        yield ModelEvent::Error(LoomError::cancel());
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    }
                }
                if cancel.is_cancelled() {
                    yield ModelEvent::Error(LoomError::cancel());
                    return;
                }

                let overflow_attempt = request.overflow_compaction_attempt;
                let overflow_messages = request.messages.clone();
                let mut stream = match next.call(request).await {
                    Ok(stream) => stream,
                    Err(error) => {
                        yield ModelEvent::Error(error);
                        return;
                    }
                };
                // Scan past all leading non-content lifecycle/metadata notices
                // (forwarding them cleanly) until either a terminal error or
                // actual assistant content arrives. Once content has been
                // emitted the caller has seen it, disarming overflow recovery.
                while let Some(event) = stream.next().await {
                    if is_lifecycle_metadata(&event) {
                        yield event;
                        continue;
                    }
                    match event {
                        ModelEvent::Error(err)
                            if err.is_context_overflow() && overflow_attempt < max_retries =>
                        {
                            let trigger = CompactionTrigger::Overflow {
                                attempt: overflow_attempt + 1,
                            };
                            yield ModelEvent::CompactionStart { trigger: trigger.clone() };
                            let allowed = if let Some(ref hooks) = hooks {
                                match run_compact_before(hooks, &overflow_messages, &cancel).await {
                                    Ok(allowed) => allowed,
                                    Err(e) => {
                                        let cancelled = cancel.is_cancelled()
                                            || e.kind == ErrorKind::Cancelled;
                                        let hook_ctx = loom_core::ReadonlyContext::default();
                                        let _ = hooks
                                            .emit(
                                                &hook_ctx,
                                                &HookEvent::CompactFailed {
                                                    error: e.message.clone(),
                                                },
                                            )
                                            .await;
                                        yield ModelEvent::CompactionEnd {
                                            trigger,
                                            outcome: CompactionOutcome::Failed,
                                            error: Some(e),
                                        };
                                        yield ModelEvent::Error(if cancelled {
                                            LoomError::cancel()
                                        } else {
                                            err
                                        });
                                        return;
                                    }
                                }
                            } else {
                                true
                            };
                            if !allowed {
                                yield ModelEvent::CompactionEnd {
                                    trigger,
                                    outcome: CompactionOutcome::Skipped,
                                    error: None,
                                };
                                yield ModelEvent::Error(if cancel.is_cancelled() {
                                    LoomError::cancel()
                                } else {
                                    err
                                });
                                return;
                            }
                            match handler.compact(CompactionRequest::new(trigger.clone(), &cancel)).await {
                                Ok(Some(messages)) => {
                                    let summary_len = messages_summary_len(&messages);
                                    yield ModelEvent::CompactionEnd {
                                        trigger,
                                        outcome: CompactionOutcome::Compacted,
                                        error: None,
                                    };
                                    yield ModelEvent::ContextReplaced { messages };
                                    if let Some(ref hooks) = hooks {
                                        let hook_ctx = loom_core::ReadonlyContext::default();
                                        let _ = hooks
                                            .emit(
                                                &hook_ctx,
                                                &HookEvent::CompactAfter { summary_len },
                                            )
                                            .await;
                                    }
                                    if cancel.is_cancelled() {
                                        yield ModelEvent::Error(LoomError::cancel());
                                    }
                                    return;
                                }
                                Ok(None) => {
                                    yield ModelEvent::CompactionEnd {
                                        trigger,
                                        outcome: CompactionOutcome::Skipped,
                                        error: None,
                                    };
                                    yield ModelEvent::Error(if cancel.is_cancelled() {
                                        LoomError::cancel()
                                    } else {
                                        err
                                    });
                                    return;
                                }
                                Err(e) => {
                                    let cancelled = cancel.is_cancelled()
                                        || e.kind == ErrorKind::Cancelled;
                                    if let Some(ref hooks) = hooks {
                                        let hook_ctx = loom_core::ReadonlyContext::default();
                                        let _ = hooks
                                            .emit(
                                                &hook_ctx,
                                                &HookEvent::CompactFailed {
                                                    error: e.message.clone(),
                                                },
                                            )
                                            .await;
                                    }
                                    yield ModelEvent::CompactionEnd {
                                        trigger,
                                        outcome: CompactionOutcome::Failed,
                                        error: Some(e),
                                    };
                                    yield ModelEvent::Error(if cancelled {
                                        LoomError::cancel()
                                    } else {
                                        err
                                    });
                                    return;
                                }
                            }
                        }
                        other => {
                            yield other;
                            while let Some(remaining) = stream.next().await {
                                yield remaining;
                            }
                            return;
                        }
                    }
                }
            }
            .boxed(),
        )
    }
}
