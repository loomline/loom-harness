//! Epoch-tracked request projection, lightweight projection ledger, and
//! per-request context reporting for `loom-runtime`.

pub mod capability_health;
pub mod epoch;
pub mod error_evidence;
pub mod ledger;
pub mod loop_guard;
pub mod pressure;
pub mod projector;
pub mod projector_commit;
mod projector_eval;
mod projector_ledger;
mod projector_overrides;
mod projector_policy;
pub mod provenance;
pub mod report;
pub mod s3_budget;
mod s3_budget_meta;
mod s3_compress;

pub use capability_health::{
    CAPABILITY_HEALTH_KIND, CAPABILITY_HEALTH_SOURCE, CapabilityHealthHook,
    CapabilityHealthSnapshot, PRIORITY_CAPABILITY_HEALTH,
};
pub use epoch::{
    EpochSwitchReason, sha256_hex, system_prompt_digest, tool_definition_digest,
    tool_definitions_with_digests, tool_schema_digest,
};
pub use error_evidence::{
    ERROR_EVIDENCE_KIND, ERROR_EVIDENCE_SOURCE_TRUSTED, ErrorEvidenceConfig, ErrorEvidenceStore,
    PRIORITY_ERROR_EVIDENCE, RuntimeErrorEvidenceHook,
};
pub use ledger::{CompactedView, FrozenOverrideKey, ProjectionLedger, S0Evaluation};
pub use loop_guard::{
    FailureLoopConfig, FailureLoopGuard, FailureLoopState, FailureLoopStats, LoopEscalation,
    PRIORITY_LOOP_GUARD,
};
pub use pressure::{AnchorState, EpochUsageAnchor, delta_since_anchor, effective_pressure};
pub use projector::{ClockFn, RuntimeRequestProjector};
pub use projector_commit::ProjectionCommitMiddleware;
pub use provenance::{DefaultProvenanceFormatter, ProvenanceFormatter};
pub use report::{
    CacheMissEvent, ContextEpochSwitchEvent, ContextReport, ContextReportObserver,
    report_to_protocol_events,
};
pub use s3_budget::{
    RuntimeRequestHook, S3BudgetConfig, S3BudgetGate, S3GateStats, deterministic_session_cache_key,
    priority_for_provenance,
};
