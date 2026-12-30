//! Composable 401 credential-refresh middleware.
//!
//! Keeps HTTP transports strictly single-attempt: when a model call returns a
//! non-retryable HTTP 401 [`ErrorKind::Auth`] on the first attempt before any
//! content event is emitted, this middleware invokes
//! [`AuthProvider::on_unauthorized`] at most once and retries the inner call
//! once via `next`.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::Either;
use loom_core::middleware::{Middleware, MiddlewareContext, MiddlewarePoint, Next};
use loom_core::{CompactionOutcome, ErrorKind, LoomError, ModelEvent, ModelRequest, ModelStream};

use crate::auth::AuthProvider;
use crate::errors::http_status_of;

/// Canonical middleware name used by `disabled_middlewares`.
pub const CREDENTIAL_REFRESH_MIDDLEWARE_NAME: &str = "credential_refresh";

/// Intercepts a leading HTTP 401 [`ErrorKind::Auth`] on `attempt <= 1`, invokes
/// [`AuthProvider::on_unauthorized`] once, and retries once via `next`.
///
/// Never retries after content has been emitted, never loops on a second 401,
/// and does not increment `retry_attempt` (credential refresh is a policy
/// recovery, not a transient backoff retry owned by `RetryMiddleware`).
pub struct CredentialRefreshMiddleware {
    auth: Arc<dyn AuthProvider>,
}

impl CredentialRefreshMiddleware {
    pub fn new(auth: Arc<dyn AuthProvider>) -> Self {
        Self { auth }
    }
}

fn is_metadata(event: &ModelEvent) -> bool {
    matches!(
        event,
        ModelEvent::CompactionStart { .. }
            | ModelEvent::CompactionEnd { .. }
            | ModelEvent::ContextReplaced { .. }
            | ModelEvent::RetryStart { .. }
            | ModelEvent::RetryEnd { .. }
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

fn is_refreshable_401(error: &LoomError, attempt: u32) -> bool {
    attempt <= 1 && error.kind == ErrorKind::Auth && http_status_of(error) == Some(401)
}

#[async_trait]
impl Middleware for CredentialRefreshMiddleware {
    fn name(&self) -> &str {
        CREDENTIAL_REFRESH_MIDDLEWARE_NAME
    }

    fn max_next_calls(&self, point: MiddlewarePoint) -> Option<u32> {
        if point == MiddlewarePoint::ModelCall {
            Some(2)
        } else {
            None
        }
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let auth = Arc::clone(&self.auth);
        Box::pin(async_stream::stream! {
            let cancel = request.attempt.cancel.clone();
            let mut request = request;
            let mut refreshed = false;

            loop {
                let mut stream = match next.call(request.clone()).await {
                    Ok(stream) => stream,
                    Err(error) => {
                        yield ModelEvent::Error(error);
                        return;
                    }
                };
                let mut leading = Vec::new();
                let first = loop {
                    let next_fut = stream.next();
                    futures::pin_mut!(next_fut);
                    match next_fut.await {
                        Some(event) if is_metadata(&event) => {
                            if let ModelEvent::ContextReplaced { messages } = &event {
                                request.messages = messages.clone();
                            }
                            leading.push(event);
                        }
                        other => break other,
                    }
                };
                let Some(first) = first else {
                    for event in leading {
                        yield event;
                    }
                    return;
                };
                if !refreshed
                    && let ModelEvent::Error(error) = &first
                    && is_refreshable_401(error, request.attempt.attempt)
                    && !cancel.is_cancelled()
                {
                    let refresh_fut = auth.on_unauthorized();
                    let cancel_fut = cancel.cancelled();
                    futures::pin_mut!(refresh_fut);
                    futures::pin_mut!(cancel_fut);
                    match futures::future::select(refresh_fut, cancel_fut).await {
                        Either::Left((Ok(true), _)) => {
                            refreshed = true;
                            if has_committed_compaction(&leading) {
                                for event in leading {
                                    yield event;
                                }
                            }
                            continue;
                        }
                        Either::Left((Ok(false), _)) => {
                            for event in leading {
                                yield event;
                            }
                            yield first;
                            return;
                        }
                        Either::Left((Err(refresh_error), _)) => {
                            for event in leading {
                                yield event;
                            }
                            yield ModelEvent::Error(refresh_error);
                            return;
                        }
                        Either::Right(_) => {
                            if has_committed_compaction(&leading) {
                                for event in leading {
                                    yield event;
                                }
                            }
                            yield ModelEvent::Error(LoomError::cancel());
                            return;
                        }
                    }
                }
                for event in leading {
                    yield event;
                }
                yield first;
                while let Some(event) = stream.next().await {
                    yield event;
                }
                return;
            }
        })
    }
}
