//! Consolidated integration test binary for `loom-compaction`.

mod attempt_context;
mod cancellation;
mod cancellation_reprojection;
mod compaction_events;
mod compaction_hooks;
mod compaction_middleware;
mod compaction_overflow_and_retry;
mod context_budget;
