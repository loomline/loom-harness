use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::future::Either;
use futures::{FutureExt, StreamExt};

use crate::cancellation::CancellationToken;
use crate::error::{ErrorPhase, LoomError};
use crate::error_records::redact_and_truncate;
use crate::event::{CompactionOutcome, ModelEvent, RetryOutcome};
use crate::middleware::{Middleware, MiddlewareContext, MiddlewarePoint, Next};
use crate::provider::{ModelRequest, ModelStream};

const MAX_INTERRUPTED_ERROR_MESSAGE_CHARS: usize = 500;
const MAX_INTERRUPTED_ERROR_CODE_CHARS: usize = 120;
const MAX_INTERRUPTED_ERROR_REQUEST_ID_CHARS: usize = 240;

fn cancelled_with_interrupted_error(err: &LoomError, attempts: u32) -> LoomError {
    let mut interrupted = serde_json::Map::new();
    interrupted.insert(
        "kind".to_string(),
        serde_json::to_value(err.kind).unwrap_or(serde_json::Value::Null),
    );
    if let Some(code) = err.provider_code.as_deref() {
        interrupted.insert(
            "provider_code".to_string(),
            serde_json::Value::String(redact_and_truncate(code, MAX_INTERRUPTED_ERROR_CODE_CHARS)),
        );
    }
    if let Some(request_id) = err.request_id.as_deref() {
        interrupted.insert(
            "request_id".to_string(),
            serde_json::Value::String(redact_and_truncate(
                request_id,
                MAX_INTERRUPTED_ERROR_REQUEST_ID_CHARS,
            )),
        );
    }
    interrupted.insert(
        "message".to_string(),
        serde_json::Value::String(redact_and_truncate(
            &err.message,
            MAX_INTERRUPTED_ERROR_MESSAGE_CHARS,
        )),
    );
    LoomError::cancel()
        .with_attempts(attempts)
        .with_details(serde_json::json!({ "interrupted_error": interrupted }))
}

/// Retry an async fallible operation using [`RetryConfig`] and
/// [`backoff_delay`], aborting promptly when `cancel` fires.
///
/// The closure receives the 0-based attempt index. Only errors with
/// `retryable == true` are retried; terminal errors carry `attempts` set to
/// the total number of attempts performed.
pub async fn retry_with_backoff<F, Fut, T>(
    config: &RetryConfig,
    cancel: &CancellationToken,
    mut op: F,
) -> Result<T, LoomError>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<T, LoomError>>,
{
    let mut attempt: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel().with_attempts(attempt));
        }
        let outcome = {
            let fut = op(attempt);
            futures::pin_mut!(fut);
            let cancel_fut = cancel.cancelled();
            futures::pin_mut!(cancel_fut);
            match futures::future::select(fut, cancel_fut).await {
                Either::Left((result, _)) => result,
                Either::Right(_) => return Err(LoomError::cancel().with_attempts(attempt + 1)),
            }
        };
        match outcome {
            Ok(value) => return Ok(value),
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(cancelled_with_interrupted_error(&err, attempt + 1));
                }
                if err.retryable && attempt < config.max_retries {
                    attempt += 1;
                    let retry_after = err.retry_after_ms.map(Duration::from_millis);
                    let delay = backoff_delay(config, attempt, retry_after);
                    // Poll cancellation first so a zero delay cannot beat a
                    // cancelled token.
                    let cancel_fut = cancel.cancelled();
                    futures::pin_mut!(cancel_fut);
                    let sleep = futures_timer::Delay::new(delay);
                    futures::pin_mut!(sleep);
                    match futures::future::select(cancel_fut, sleep).await {
                        Either::Left(_) => {
                            return Err(cancelled_with_interrupted_error(&err, attempt));
                        }
                        Either::Right(_) => continue,
                    }
                }
                return Err(err.with_attempts(attempt + 1));
            }
        }
    }
}

/// Retry policy for model calls: the single owner of retry decisions in the
/// harness so providers only classify errors and never retry internally.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub jitter: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            jitter: true,
        }
    }
}

impl RetryConfig {
    pub fn new(max_retries: u32, initial_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            max_retries,
            initial_backoff,
            max_backoff,
            jitter: true,
        }
    }

    pub fn with_jitter(mut self, jitter: bool) -> Self {
        self.jitter = jitter;
        self
    }
}

/// Lifecycle notices that carry no model content. The retry loop looks past
/// them when deciding whether a call has emitted anything the client has seen.
fn is_metadata(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::CompactionStart { .. }
            | ModelEvent::CompactionEnd { .. }
            | ModelEvent::ContextReplaced { .. }
    )
}

fn has_committed_compaction(leading: &[ModelEvent]) -> bool {
    leading.iter().any(|event| {
        matches!(
            event,
            ModelEvent::CompactionEnd {
                outcome: CompactionOutcome::Compacted,
                ..
            } | ModelEvent::ContextReplaced { .. }
        )
    })
}

fn drain_ready_metadata(
    stream: &mut ModelStream,
    leading: &mut Vec<ModelEvent>,
    request: &mut ModelRequest,
    latest_context_replaced: &mut Option<Vec<crate::message::Message>>,
    attempt_replaced_context: &mut bool,
) {
    loop {
        let next_fut = stream.next();
        futures::pin_mut!(next_fut);
        match next_fut.now_or_never() {
            Some(Some(event)) if is_metadata(&event) => {
                if let ModelEvent::ContextReplaced { messages } = &event {
                    request.messages = messages.clone();
                    *latest_context_replaced = Some(messages.clone());
                    *attempt_replaced_context = true;
                }
                leading.push(event);
            }
            _ => break,
        }
    }
}

/// Random fraction in [0, 1) derived from the clock without a PRNG dependency.
fn jitter_fraction(attempt: u32) -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ (attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x as f64) / (u64::MAX as f64)
}

/// Computes the delay before retry `attempt` (1-based). A server-provided
/// `retry_after` wins (clamped to `max_backoff`) and never gets jitter;
/// otherwise exponential backoff `initial * 2^(attempt-1)` clamped to
/// `max_backoff`, with ±25% jitter when enabled.
pub fn backoff_delay(
    config: &RetryConfig,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    if let Some(retry_after) = retry_after {
        return retry_after.min(config.max_backoff);
    }
    let shift = attempt.saturating_sub(1).min(31);
    let base = config
        .initial_backoff
        .saturating_mul(1u32 << shift)
        .min(config.max_backoff);
    if !config.jitter {
        return base;
    }
    let factor = 0.75 + 0.5 * jitter_fraction(attempt);
    let delay_ms = (base.as_secs_f64() * 1000.0 * factor).max(0.0);
    let jittered = Duration::from_millis(delay_ms.round() as u64);
    jittered.min(config.max_backoff)
}

/// Middleware that retries model calls on retryable errors and surfaces
/// `RetryStart`/`RetryEnd` events for streaming consumers. Never retries once
/// the downstream stream has emitted content.
pub struct RetryMiddleware {
    config: RetryConfig,
}

impl RetryMiddleware {
    pub fn new(config: RetryConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &RetryConfig {
        &self.config
    }
}

impl Default for RetryMiddleware {
    fn default() -> Self {
        Self::new(RetryConfig::default())
    }
}

#[async_trait]
impl Middleware for RetryMiddleware {
    fn name(&self) -> &str {
        "retry"
    }

    fn max_next_calls(&self, point: MiddlewarePoint) -> Option<u32> {
        if point == MiddlewarePoint::ModelCall {
            Some(self.config.max_retries.saturating_add(2))
        } else {
            None
        }
    }

    fn allows_retry_attempt_increment(&self) -> bool {
        true
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let config = self.config.clone();
        Box::pin(
            async_stream::stream! {
                let max_retries = config.max_retries;
                let cancel = request.attempt.cancel.clone();
                let mut request = request;
                let mut latest_context_replaced: Option<Vec<crate::message::Message>> = None;
                let mut attempt: u32 = 0;
                'retry: loop {
                    if attempt > 0 {
                        request.attempt = request.attempt.next_attempt();
                        request.retry_attempt = attempt;
                    }
                    let mut stream = match next.call(request.clone()).await {
                        Ok(stream) => stream,
                        Err(error) => {
                            yield ModelEvent::Error(error);
                            return;
                        }
                    };
                    // Compaction lifecycle notices can precede the provider's
                    // first event when CompactionMiddleware runs inside this
                    // one. They are metadata, not content: buffer them so a
                    // retryable leading error is still retried, and discard the
                    // failed attempt's notices instead of replaying them.
                    // `ContextReplaced` is stateful: retain the latest snapshot
                    // so retry attempts send the compacted transcript and the
                    // agent updates its working transcript on exit.
                    let mut leading = Vec::new();
                    let mut attempt_replaced_context = false;
                    let mut flushed_post_commit_leading = false;
                    let first = loop {
                        if attempt_replaced_context
                            && cancel.is_cancelled()
                            && !flushed_post_commit_leading
                        {
                            // Compaction already committed and cancellation is
                            // active: deliver `CompactionStart`/`CompactionEnd`
                            // /`ContextReplaced` to `Agent` immediately so
                            // `Agent` enters post-commit drain mode before we
                            // await any async `CompactAfter` hook on `stream`.
                            flushed_post_commit_leading = true;
                            for event in leading.drain(..) {
                                yield event;
                            }
                        }
                        let next_fut = stream.next();
                        futures::pin_mut!(next_fut);
                        if attempt_replaced_context && flushed_post_commit_leading {
                            match next_fut.await {
                                Some(event) if is_metadata(&event) => {
                                    if let ModelEvent::ContextReplaced { messages } = &event {
                                        request.messages = messages.clone();
                                        latest_context_replaced = Some(messages.clone());
                                    }
                                    yield event;
                                }
                                other => break other,
                            }
                            continue;
                        }
                        let cancel_fut = cancel.cancelled();
                        futures::pin_mut!(cancel_fut);
                        match futures::future::select(next_fut, cancel_fut).await {
                            Either::Left((Some(event), _)) if is_metadata(&event) => {
                                if let ModelEvent::ContextReplaced { messages } = &event {
                                    request.messages = messages.clone();
                                    latest_context_replaced = Some(messages.clone());
                                    attempt_replaced_context = true;
                                }
                                leading.push(event);
                            }
                            Either::Left((other, _)) => break other,
                            Either::Right((_, pending_next)) => {
                                if attempt_replaced_context {
                                    // Cancellation arrived mid-`CompactAfter`:
                                    // flush committed compaction notices to
                                    // `Agent` first while keeping `pending_next`
                                    // alive, then finish draining `CompactAfter`.
                                    if !flushed_post_commit_leading {
                                        flushed_post_commit_leading = true;
                                        for event in leading.drain(..) {
                                            yield event;
                                        }
                                    }
                                    match pending_next.await {
                                        Some(event) if is_metadata(&event) => {
                                            if let ModelEvent::ContextReplaced { messages } = &event
                                            {
                                                request.messages = messages.clone();
                                                latest_context_replaced = Some(messages.clone());
                                            }
                                            yield event;
                                            continue;
                                        }
                                        other => break other,
                                    }
                                }
                                drain_ready_metadata(
                                    &mut stream,
                                    &mut leading,
                                    &mut request,
                                    &mut latest_context_replaced,
                                    &mut attempt_replaced_context,
                                );
                                if !attempt_replaced_context
                                    && let Some(messages) = latest_context_replaced.take()
                                {
                                    yield ModelEvent::ContextReplaced { messages };
                                }
                                if has_committed_compaction(&leading) {
                                    for event in leading {
                                        yield event;
                                    }
                                }
                                if attempt > 0 {
                                    yield ModelEvent::RetryEnd {
                                        attempt,
                                        outcome: RetryOutcome::Cancelled,
                                    };
                                }
                                yield ModelEvent::Error(LoomError::cancel());
                                break 'retry;
                            }
                        }
                    };
                    let Some(first) = first else {
                        if cancel.is_cancelled() {
                            if !attempt_replaced_context
                                && let Some(messages) = latest_context_replaced.take()
                            {
                                yield ModelEvent::ContextReplaced { messages };
                            }
                            if has_committed_compaction(&leading) {
                                for event in leading {
                                    yield event;
                                }
                            }
                            if attempt > 0 {
                                yield ModelEvent::RetryEnd {
                                    attempt,
                                    outcome: RetryOutcome::Cancelled,
                                };
                            }
                            yield ModelEvent::Error(LoomError::cancel().with_attempts(attempt + 1));
                            break;
                        }
                        if attempt_replaced_context {
                            // Compaction ended the inner stream cleanly after
                            // emitting `ContextReplaced` so `Agent` can
                            // re-project. Close any open retry notice without
                            // synthesizing an empty-stream error.
                            for event in leading {
                                yield event;
                            }
                            if attempt > 0 {
                                yield ModelEvent::RetryEnd {
                                    attempt,
                                    outcome: RetryOutcome::Succeeded,
                                };
                            }
                            break;
                        }
                        let empty_err = LoomError::provider("model stream ended without events")
                            .with_phase(ErrorPhase::Stream)
                            .with_attempts(attempt + 1);
                        if attempt < max_retries {
                            attempt += 1;
                            let delay = backoff_delay(&config, attempt, None);
                            let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                            yield ModelEvent::RetryStart {
                                attempt,
                                delay_ms,
                                reason: empty_err.clone(),
                            };
                            let cancel_fut = cancel.cancelled();
                            futures::pin_mut!(cancel_fut);
                            let sleep = futures_timer::Delay::new(delay);
                            futures::pin_mut!(sleep);
                            match futures::future::select(cancel_fut, sleep).await {
                                Either::Left(_) => {
                                    if !attempt_replaced_context
                                        && let Some(messages) = latest_context_replaced.take()
                                    {
                                        yield ModelEvent::ContextReplaced { messages };
                                    }
                                    if has_committed_compaction(&leading) {
                                        for event in leading {
                                            yield event;
                                        }
                                    }
                                    yield ModelEvent::RetryEnd {
                                        attempt,
                                        outcome: RetryOutcome::Cancelled,
                                    };
                                    yield ModelEvent::Error(cancelled_with_interrupted_error(
                                        &empty_err,
                                        attempt,
                                    ));
                                    break;
                                }
                                Either::Right(_) => continue,
                            }
                        }
                        if let Some(messages) = latest_context_replaced.take() {
                            yield ModelEvent::ContextReplaced { messages };
                        }
                        for event in leading {
                            yield event;
                        }
                        if attempt > 0 {
                            yield ModelEvent::RetryEnd {
                                attempt,
                                outcome: RetryOutcome::Exhausted,
                            };
                        }
                        yield ModelEvent::Error(empty_err);
                        break;
                    };
                    match first {
                        ModelEvent::Error(err) => {
                            // A cancellation that arrived while the stream was
                            // in flight wins over the error it interrupted,
                            // after flushing any committed compaction notices.
                            if cancel.is_cancelled() {
                                if !attempt_replaced_context
                                    && let Some(messages) = latest_context_replaced.take()
                                {
                                    yield ModelEvent::ContextReplaced { messages };
                                }
                                if has_committed_compaction(&leading) {
                                    for event in leading {
                                        yield event;
                                    }
                                }
                                if attempt > 0 {
                                    yield ModelEvent::RetryEnd {
                                        attempt,
                                        outcome: RetryOutcome::Cancelled,
                                    };
                                }
                                yield ModelEvent::Error(cancelled_with_interrupted_error(
                                    &err,
                                    attempt + 1,
                                ));
                                break;
                            }
                            let can_retry = err.retryable && attempt < max_retries;
                            if can_retry {
                                attempt += 1;
                                let retry_after =
                                    err.retry_after_ms.map(Duration::from_millis);
                                let delay = backoff_delay(&config, attempt, retry_after);
                                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                                yield ModelEvent::RetryStart {
                                    attempt,
                                    delay_ms,
                                    reason: err.clone(),
                                };
                                // Poll cancellation first: an expired zero
                                // delay must not win over a cancelled token.
                                let cancel_fut = cancel.cancelled();
                                futures::pin_mut!(cancel_fut);
                                let sleep = futures_timer::Delay::new(delay);
                                futures::pin_mut!(sleep);
                                match futures::future::select(cancel_fut, sleep).await {
                                    Either::Left(_) => {
                                        if !attempt_replaced_context
                                            && let Some(messages) = latest_context_replaced.take()
                                        {
                                            yield ModelEvent::ContextReplaced { messages };
                                        }
                                        if has_committed_compaction(&leading) {
                                            for event in leading {
                                                yield event;
                                            }
                                        }
                                        yield ModelEvent::RetryEnd {
                                            attempt,
                                            outcome: RetryOutcome::Cancelled,
                                        };
                                        yield ModelEvent::Error(cancelled_with_interrupted_error(
                                            &err,
                                            attempt,
                                        ));
                                        break;
                                    }
                                    Either::Right(_) => continue,
                                }
                            }
                            if !attempt_replaced_context
                                && let Some(messages) = latest_context_replaced.take()
                            {
                                yield ModelEvent::ContextReplaced { messages };
                            }
                            for event in leading {
                                yield event;
                            }
                            if attempt > 0 {
                                yield ModelEvent::RetryEnd {
                                    attempt,
                                    outcome: RetryOutcome::Exhausted,
                                };
                            }
                            yield ModelEvent::Error(err.with_attempts(attempt + 1));
                            break;
                        }
                        other => {
                            if !attempt_replaced_context
                                && let Some(messages) = latest_context_replaced.take()
                            {
                                yield ModelEvent::ContextReplaced { messages };
                            }
                            for event in leading {
                                yield event;
                            }
                            if attempt > 0 {
                                yield ModelEvent::RetryEnd {
                                    attempt,
                                    outcome: RetryOutcome::Succeeded,
                                };
                            }
                            yield other;
                            loop {
                                let next_fut = stream.next();
                                futures::pin_mut!(next_fut);
                                let cancel_fut = cancel.cancelled();
                                futures::pin_mut!(cancel_fut);
                                match futures::future::select(next_fut, cancel_fut).await {
                                    Either::Left((Some(event), _)) => {
                                        if cancel.is_cancelled() {
                                            if matches!(
                                                event,
                                                ModelEvent::RetryEnd { .. }
                                                    | ModelEvent::CompactionEnd { .. }
                                                    | ModelEvent::ContextReplaced { .. }
                                            ) {
                                                yield event;
                                                continue;
                                            }
                                            // For a retried attempt RetryEnd(Succeeded)
                                            // is already emitted, so cancellation only
                                            // ends the stream with the cancelled error.
                                            yield ModelEvent::Error(LoomError::cancel());
                                            break;
                                        }
                                        yield event;
                                    }
                                    Either::Left((None, _)) => {
                                        if cancel.is_cancelled() {
                                            yield ModelEvent::Error(LoomError::cancel());
                                        }
                                        break;
                                    }
                                    Either::Right((_, _)) => {
                                        yield ModelEvent::Error(LoomError::cancel());
                                        break;
                                    }
                                }
                            }
                            break;
                        }
                    }
                }
            }
            .boxed(),
        )
    }
}
