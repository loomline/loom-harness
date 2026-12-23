use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::cancellation::CancellationToken;
use crate::error::LoomError;

/// Maximum length accepted for a W3C `traceparent` value.
pub const MAX_TRACEPARENT_LEN: usize = 128;
/// Maximum number of baggage entries retained in a [`TraceContext`].
pub const MAX_BAGGAGE_ENTRIES: usize = 32;
/// Maximum byte length accepted for a baggage key.
pub const MAX_BAGGAGE_KEY_LEN: usize = 64;
/// Maximum byte length accepted for a baggage value.
pub const MAX_BAGGAGE_VALUE_LEN: usize = 256;

/// Monotonic deadline for an invocation, attempt, or operation.
///
/// Crosses process boundaries as remaining duration rather than sender
/// wall-clock timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn from_instant(instant: Instant) -> Self {
        Self(instant)
    }

    pub fn from_duration(duration: Duration) -> Option<Self> {
        Instant::now().checked_add(duration).map(Self)
    }

    pub fn as_instant(self) -> Instant {
        self.0
    }

    pub fn remaining(self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }

    pub fn remaining_ms(self) -> u64 {
        u64::try_from(self.remaining().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn is_expired(self) -> bool {
        Instant::now() >= self.0
    }

    pub fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }
}

/// Cooperative drain flag indicating new work should stop while in-flight
/// work finishes or persists cleanly.
#[derive(Debug, Clone, Default)]
pub struct DrainSignal {
    draining: Arc<AtomicBool>,
}

impl DrainSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        self.draining.store(true, Ordering::Release);
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }
}

fn is_valid_trace_token(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b',' && b != b';' && b != b'=')
}

fn is_valid_traceparent(value: &str) -> bool {
    value.len() <= MAX_TRACEPARENT_LEN
        && !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Bounded, validated distributed trace metadata carried across execution
/// boundaries without ambient task-local state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TraceContext {
    pub traceparent: Option<String>,
    pub baggage: BTreeMap<String, String>,
}

impl TraceContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_traceparent(mut self, traceparent: impl Into<String>) -> Result<Self, LoomError> {
        let traceparent = traceparent.into();
        if !is_valid_traceparent(&traceparent) {
            return Err(LoomError::config("invalid traceparent value"));
        }
        self.traceparent = Some(traceparent);
        Ok(self)
    }

    pub fn insert_baggage(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), LoomError> {
        let key = key.into();
        let value = value.into();
        if !is_valid_trace_token(&key, MAX_BAGGAGE_KEY_LEN) {
            return Err(LoomError::config("invalid baggage key"));
        }
        if value.len() > MAX_BAGGAGE_VALUE_LEN || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(LoomError::config("invalid baggage value"));
        }
        if !self.baggage.contains_key(&key) && self.baggage.len() >= MAX_BAGGAGE_ENTRIES {
            return Err(LoomError::config("baggage entry limit exceeded"));
        }
        self.baggage.insert(key, value);
        Ok(())
    }

    /// Return a deterministic bounded copy dropping any invalid entries.
    pub fn sanitized_baggage(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (key, value) in &self.baggage {
            if out.len() >= MAX_BAGGAGE_ENTRIES {
                break;
            }
            if is_valid_trace_token(key, MAX_BAGGAGE_KEY_LEN)
                && value.len() <= MAX_BAGGAGE_VALUE_LEN
                && value.bytes().all(|b| b.is_ascii_graphic())
            {
                out.insert(key.clone(), value.clone());
            }
        }
        out
    }
}

/// Pure port for shared execution budget accounting.
pub trait ExecutionBudget: Send + Sync {
    fn remaining_units(&self) -> Option<f64>;

    fn is_exhausted(&self) -> bool {
        self.remaining_units().is_some_and(|u| u <= 0.0)
    }

    fn consume(&self, units: f64) -> Result<(), LoomError>;
}

/// Cloneable handle around an [`ExecutionBudget`].
#[derive(Clone)]
pub struct ExecutionBudgetHandle {
    inner: Arc<dyn ExecutionBudget>,
}

impl fmt::Debug for ExecutionBudgetHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionBudgetHandle")
            .field("remaining_units", &self.inner.remaining_units())
            .finish()
    }
}

impl ExecutionBudgetHandle {
    pub fn new(budget: Arc<dyn ExecutionBudget>) -> Self {
        Self { inner: budget }
    }

    pub fn remaining_units(&self) -> Option<f64> {
        self.inner.remaining_units()
    }

    pub fn is_exhausted(&self) -> bool {
        self.inner.is_exhausted()
    }

    pub fn consume(&self, units: f64) -> Result<(), LoomError> {
        self.inner.consume(units)
    }
}

/// Control handles shared across an invocation and narrowed for child
/// operations.
#[derive(Debug, Clone, Default)]
pub struct ExecutionControl {
    pub cancel: CancellationToken,
    pub deadline: Option<Deadline>,
    pub drain: DrainSignal,
    pub budget: Option<ExecutionBudgetHandle>,
    pub trace: TraceContext,
}

impl ExecutionControl {
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            deadline: None,
            drain: DrainSignal::new(),
            budget: None,
            trace: TraceContext::new(),
        }
    }

    /// Derive controls for a child operation: child cancellation token and
    /// deadline narrowed to `min(self.deadline, local_deadline)`.
    pub fn child_for_operation(&self, local_deadline: Option<Deadline>) -> Self {
        let deadline = match (self.deadline, local_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Self {
            cancel: self.cancel.child_token(),
            deadline,
            drain: self.drain.clone(),
            budget: self.budget.clone(),
            trace: self.trace.clone(),
        }
    }

    pub fn remaining_timeout_ms(&self) -> Option<u64> {
        self.deadline.map(Deadline::remaining_ms)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn is_expired(&self) -> bool {
        self.deadline.is_some_and(Deadline::is_expired)
    }
}
