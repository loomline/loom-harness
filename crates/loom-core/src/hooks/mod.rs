//! Unified hook contracts, dispatch semantics, closed catalog, decision enums,
//! snapshot registry with strike-count quarantine, and payload-free audit types.

mod audit;
mod catalog;
mod decisions;
mod dispatch;
mod registry;

pub use audit::{
    DEFAULT_HOOK_QUARANTINE_STRIKES, DEFAULT_MAX_CONTINUATIONS, HookAuditRecord,
    HookDispatchSummary, MAX_AUDIT_RECORDS,
};
pub use catalog::{HookDispatchKind, HookEvent, HookFailurePolicy, HookPoint};
pub use decisions::{
    ContextItem, ContextTransform, InputClaimOutcome, InputClaimed, ModelSelectionAction,
    ModelSelectionContext, ProviderHeaderContext, RequestContext, ToolCallContext, ToolCallPayload,
    ToolGate, ToolResultAction, TurnControl, TurnEndAction, Verdict,
};
pub use registry::{Hook, HookRegistration, HookRegistry, HookSubscription};
