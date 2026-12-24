//! Optional domain-agnostic multi-agent collaboration primitives.
//!
//! Provides durable shared boards with `@mention` parsing and auto-wake hooks,
//! versioned named milestone artifact indexing over [`loom_artifacts::BlobStore`],
//! generic approval-gate helpers reusing [`loom_core::PendingInteraction`], and
//! orchestrator successor-handoff descriptors.

pub mod approval_gate;
pub mod board;
pub mod board_store;
pub mod handoff;
pub mod milestones;
pub mod util;

pub use approval_gate::{
    ApprovalGateHandler, ApprovalGateOutcome, ApprovalGateRequest, DEFAULT_APPROVAL_OPTIONS,
    approval_gate_to_interaction, parse_approval_gate_resolution,
};
pub use board::{
    BOARD_POINTER_NAMESPACE, BoardAdjacencyEdge, BoardFilter, BoardPointer, BoardPost,
    BoardPostsView, BoardReadCursor, MentionTarget, find_board_pointers, parse_mentions,
    parse_mentions_with_groups, record_board_pointer,
};
pub use board_store::{
    BoardPostHook, BoardStore, BoardWakeHook, FileBoardStore, MemoryBoardStore, SharedBoardService,
};
pub use handoff::{HandoffDescriptor, HandoffResult, SessionHandoffHandler};
pub use milestones::{
    FileMilestoneIndex, MemoryMilestoneIndex, MilestoneArtifactRecord, MilestoneArtifactStore,
    MilestoneIndex,
};
pub use util::{now_ms, validate_safe_id};
