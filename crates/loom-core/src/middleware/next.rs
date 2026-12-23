use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::json;

use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::hooks::ToolCallContext;
use crate::message::{Message, ToolResult};
use crate::prompt::SystemPrompt;
use crate::provider::{ModelRequest, ModelStream};

use super::context::MiddlewarePoint;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Continuation passed to the next layer of the onion. Owned and `'static` so
/// middleware can move it into the future they return. Model calls are
/// repeatable (`Fn` + `Clone` via `Arc`) so middleware can retry within the
/// registration's `max_next_calls` budget.
pub type ModelCallNext = Arc<dyn Fn(ModelRequest) -> BoxFuture<'static, ModelStream> + Send + Sync>;
pub type ToolCallNext = Box<dyn FnOnce(ToolCallContext) -> BoxFuture<'static, ToolResult> + Send>;
pub type CompactionNext =
    Box<dyn FnOnce(Vec<Message>) -> BoxFuture<'static, Result<String, LoomError>> + Send>;
pub type SystemPromptNext =
    Box<dyn FnOnce(SystemPrompt) -> BoxFuture<'static, Result<SystemPrompt, LoomError>> + Send>;

/// Construct the structured error returned when a middleware exceeds its
/// `max_next_calls` ceiling.
pub fn next_limit_error(point: MiddlewarePoint, name: &str, limit: u32) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!(
            "middleware `{name}` exceeded max_next_calls limit ({limit}) on `{}`",
            point.as_str()
        ),
    )
    .with_retryable(false)
    .with_phase(ErrorPhase::Middleware)
    .with_details(json!({
        "code": "middleware_next_limit",
        "point": point.as_str(),
        "middleware": name,
        "limit": limit,
    }))
}

/// Shared atomic counter enforcing a middleware layer's `max_next_calls` cap.
#[derive(Clone, Debug)]
pub struct NextBudget {
    calls: Arc<AtomicU32>,
    limit: u32,
}

impl NextBudget {
    pub fn new(limit: u32) -> Self {
        Self {
            calls: Arc::new(AtomicU32::new(0)),
            limit,
        }
    }

    pub fn attempts(&self) -> u32 {
        self.calls.load(Ordering::Acquire)
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn remaining(&self) -> u32 {
        self.limit.saturating_sub(self.attempts())
    }

    /// Consume one call slot, returning the 1-based attempt index or a
    /// structured middleware limit error.
    pub fn try_acquire(&self, point: MiddlewarePoint, name: &str) -> Result<u32, LoomError> {
        let mut current = self.calls.load(Ordering::Acquire);
        loop {
            if current >= self.limit {
                return Err(next_limit_error(point, name, self.limit));
            }
            match self.calls.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(current + 1),
                Err(observed) => current = observed,
            }
        }
    }
}

/// Typed, bounded continuation wrapper for around-advice invocations.
pub struct Next<Req, Resp> {
    point: MiddlewarePoint,
    name: String,
    budget: NextBudget,
    inner: Arc<dyn Fn(Req) -> BoxFuture<'static, Resp> + Send + Sync>,
}

impl<Req, Resp> Clone for Next<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            point: self.point,
            name: self.name.clone(),
            budget: self.budget.clone(),
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<Req, Resp> Next<Req, Resp> {
    pub fn new(
        point: MiddlewarePoint,
        name: impl Into<String>,
        limit: u32,
        inner: impl Fn(Req) -> BoxFuture<'static, Resp> + Send + Sync + 'static,
    ) -> Self {
        Self {
            point,
            name: name.into(),
            budget: NextBudget::new(limit),
            inner: Arc::new(inner),
        }
    }

    pub fn point(&self) -> MiddlewarePoint {
        self.point
    }

    pub fn attempts(&self) -> u32 {
        self.budget.attempts()
    }

    pub fn remaining(&self) -> u32 {
        self.budget.remaining()
    }

    pub fn limit(&self) -> u32 {
        self.budget.limit()
    }

    pub async fn call(&self, request: Req) -> Result<Resp, LoomError> {
        let _attempt = self.budget.try_acquire(self.point, &self.name)?;
        Ok((self.inner)(request).await)
    }
}
