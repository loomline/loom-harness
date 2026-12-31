//! Pure zero-I/O execution context contracts: identity, lineage, control,
//! typed state overlays, suspension requests, operation commit ports, and
//! capability-scoped context views.

mod commit;
mod context;
mod control;
mod digest;
mod identity;
mod services;
mod state;

pub use commit::{
    EffectCommitPort, NoopOperationCommitPort, OperationCommitPort, OperationIntentRecord,
    OperationOutcomeRecord, OperationOutcomeStatus, ReplaySafety,
};
pub use context::{Context, InvocationContext, ModelAttemptContext, ReadonlyContext};
pub use control::{
    Deadline, DrainSignal, ExecutionBudget, ExecutionBudgetHandle, ExecutionControl,
    MAX_BAGGAGE_ENTRIES, MAX_BAGGAGE_KEY_LEN, MAX_BAGGAGE_VALUE_LEN, MAX_TRACEPARENT_LEN,
    TraceContext,
};
pub use digest::{canonical_arguments_digest, canonical_json, sha256_hex};
pub use identity::{
    AgentEventEnvelope, CommitSeq, ExecutionEnvelope, ExecutionFrame, ExecutionRef,
    ExecutionTrigger, InvocationIdentity, OperationKind,
};
pub use services::{ExecutionServices, NoopExecutionServices};
pub(crate) use state::PostDeliveryCallbacks;
pub use state::{
    EffectCollector, ExecutionEffects, MemoryStateAccessor, MergedBatchEffects, NoopStateAccessor,
    StateAccessor, StateDelta, StateKey, StateOperation, StateScope, SuspensionHeader,
    SuspensionRequest, SuspensionResolutionEntry, ToolResumeContext, merge_batch_effects,
};
