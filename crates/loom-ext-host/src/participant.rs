//! Lifecycle participant protocol for atomic generation reload, rollback,
//! quiesce, commit, post-commit, and shutdown in [`CompositeExtensionHost`].
//!
//! Built-in generation-scoped host services implement [`GenerationParticipant`]
//! and secondary hosts may register custom services via
//! [`crate::CompositeHostBuilder::with_generation_participant`].

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_ext::abi::{BusService, ExtensionContributionSet};
use tracing::warn;

/// Opaque per-participant state carried across phases of a single reload
/// transaction without leaking concrete service types into the reload engine.
pub type ParticipantState = Box<dyn Any + Send>;

/// Synchronous commit context passed to [`GenerationParticipant::on_commit_sync`]
/// immediately before the router grants and active generation snapshot swap.
pub struct GenerationCommitContext<'a> {
    /// Previously active generation, or `None` on initial load.
    pub outgoing_generation: Option<u64>,
    /// Generation about to become active.
    pub new_generation: u64,
    /// Accepted contributions for `new_generation` (empty during shutdown).
    pub contributions: &'a ExtensionContributionSet,
}

/// Lifecycle participant notified by [`crate::CompositeExtensionHost`] across
/// candidate staging, rollback, quiesce, synchronous commit, post-commit, and
/// shutdown.
///
/// # Commit Atomicity Invariant
/// - [`Self::on_stage`] and [`Self::on_rollback_sync`] run synchronously.
/// - [`Self::on_quiesce`] runs asynchronously while `PreparedReload` remains
///   armed, so cancelling `commit_reload` mid-await triggers
///   [`Self::on_rollback_sync`] while outgoing adapters remain alive.
/// - [`Self::on_commit_sync`] runs synchronously with zero `.await` points
///   alongside the router grant update and active generation swap.
/// - Outgoing adapter shutdown and [`Self::on_post_commit`] run asynchronously
///   strictly after `PreparedReload` is disarmed, so cancelling teardown or
///   external broker/I/O awaits never destroys the outgoing generation before
///   commit or leaves in-memory state split-brain.
#[async_trait]
pub trait GenerationParticipant: Send + Sync {
    /// Called synchronously when `candidate_generation` is staged before
    /// candidate adapters load.
    fn on_stage(&self, _candidate_generation: u64) {}

    /// Called synchronously when a staged candidate generation is aborted,
    /// fails validation/load, or is dropped without committing (including
    /// mid-await cancellation).
    fn on_rollback_sync(&self, _staged_generation: u64) {}

    /// Called asynchronously during candidate failure/abort/drop teardown
    /// after [`Self::on_rollback_sync`], while the reload lock is still held.
    async fn on_rollback_async(&self, _staged_generation: u64, _grace: Duration) {}

    /// Called asynchronously while quiescing `outgoing_generation` before
    /// commit. `PreparedReload` remains armed across this await.
    ///
    /// Returning `Some(state)` passes it to [`Self::on_after_activate`] only
    /// after commit and `SessionStart` complete; if commit is cancelled
    /// mid-await, the returned state is dropped with the future.
    async fn on_quiesce(
        &self,
        _outgoing_generation: u64,
        _grace: Duration,
    ) -> Option<ParticipantState> {
        None
    }

    /// Called synchronously with zero `.await` points immediately before the
    /// active generation snapshot swaps.
    ///
    /// Returning `Some(plan)` passes it to [`Self::on_post_commit`] strictly
    /// after `PreparedReload` is disarmed.
    fn on_commit_sync(&self, _ctx: &GenerationCommitContext<'_>) -> Option<ParticipantState> {
        None
    }

    /// Called asynchronously strictly after the synchronous commit section
    /// completes and `PreparedReload` is disarmed, before `SessionStart`.
    async fn on_post_commit(&self, _plan: ParticipantState) {}

    /// Called asynchronously after `SessionStart` completes on reload, with
    /// the state returned by [`Self::on_quiesce`].
    async fn on_after_activate(&self, _quiesce_state: ParticipantState) {}

    /// Called asynchronously during host shutdown to quiesce
    /// `active_generation`. Defaults to delegating to [`Self::on_quiesce`] and
    /// discarding any reload-only state.
    async fn on_shutdown(&self, active_generation: u64, grace: Duration) {
        let _ = self.on_quiesce(active_generation, grace).await;
    }
}

/// Adapts a generic [`BusService`] installed via `with_bus_service` into a
/// [`GenerationParticipant`] so bus draining uses the uniform participant path.
pub(crate) struct BusDrainParticipant(pub(crate) Arc<dyn BusService>);

#[async_trait]
impl GenerationParticipant for BusDrainParticipant {
    async fn on_quiesce(
        &self,
        outgoing_generation: u64,
        grace: Duration,
    ) -> Option<ParticipantState> {
        if let Err(err) = self.0.drain(outgoing_generation, grace).await {
            warn!(
                generation = outgoing_generation,
                error = %err,
                "bus drain failed during generation quiesce"
            );
        }
        None
    }
}
