//! Epoch-tracked request projection, lightweight projection ledger, and
//! per-request context reporting for `loom-runtime`.

pub mod anti_loop;
pub mod epoch;
pub mod ledger;
pub mod pressure;
pub mod projector;
pub mod projector_commit;
mod projector_overrides;
pub mod provenance;
pub mod report;
pub mod s3_budget;
mod s3_compress;

pub use anti_loop::{AntiLoopConfig, AntiLoopHook, PRIORITY_ANTI_LOOP};
pub use epoch::{
    EpochSwitchReason, sha256_hex, system_prompt_digest, tool_definition_digest,
    tool_definitions_with_digests, tool_schema_digest,
};
pub use ledger::{CompactedView, FrozenOverrideKey, ProjectionLedger, S0Evaluation};
pub use pressure::{AnchorState, EpochUsageAnchor, delta_since_anchor, effective_pressure};
pub use projector::{ClockFn, DEFAULT_IDLE_CACHE_TTL, RuntimeRequestProjector};
pub use projector_commit::ProjectionCommitMiddleware;
pub use provenance::{DefaultProvenanceFormatter, ProvenanceFormatter};
pub use report::{ContextReport, ContextReportObserver};
pub use s3_budget::{
    S3BudgetConfig, S3BudgetGate, S3GateStats, deterministic_session_cache_key,
    priority_for_provenance,
};
