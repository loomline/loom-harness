/// Pure host service port attached to [`InvocationContext`](super::InvocationContext).
///
/// Concrete capability services live in `loom-runtime` and capability crates;
/// `loom-core` never depends on I/O, storage, or an open string-to-`Any`
/// registry.
pub trait ExecutionServices: Send + Sync {
    /// Human-readable label for diagnostics and tests.
    fn service_name(&self) -> &str {
        "noop"
    }

    /// Optional clock source returning Unix epoch milliseconds.
    fn now_unix_ms(&self) -> Option<u64> {
        None
    }
}

/// Default no-op [`ExecutionServices`] implementation.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopExecutionServices;

impl ExecutionServices for NoopExecutionServices {}
