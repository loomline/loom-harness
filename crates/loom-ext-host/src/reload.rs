//! Externalized two-phase atomic reload (`prepare_reload` / `commit_reload` /
//! `abort_reload`) for [`CompositeExtensionHost`].
//!
//! [`PreparedReload`] owns the host's reload mutex guard for the entire
//! prepare -> validate -> commit/abort transaction so concurrent reload or
//! shutdown calls cannot interleave with staged router grants or staged UI
//! state. Dropping a [`PreparedReload`] without committing or aborting (or
//! cancelling [`CompositeExtensionHost::prepare_reload`] mid-await) runs a
//! synchronous backstop that revokes staged grants/leases, cancels candidate
//! timers, discards staged UI descriptors, and moves the reload mutex guard
//! into a spawned teardown task until candidate adapter shutdown and job
//! cancellation finish.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, AdapterPreview, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, HostCapabilities, LifecycleEvent, SessionShutdownReason,
    SessionStartReason,
};
use tokio::sync::OwnedMutexGuard;
use tracing::warn;

use crate::composite::{
    ActiveGeneration, CompositeExtensionHost, ExtensionSource, ReloadReport, build_extension_infos,
};
use crate::router::ScopedServiceRouter;
use crate::services::jobs::ScopedJobService;
use crate::services::timer::LazyTimerService;
use crate::services::ui::ScopedUiService;

/// Effective capability token set granted to a loaded extension instance.
pub type GrantedCapabilities = BTreeSet<String>;

type PreviewValidator<'a> = &'a (dyn Fn(&AdapterPreview) -> Result<(), LoomError> + Sync);

fn rollback_staged_sync(
    generation: u64,
    router: &ScopedServiceRouter,
    timer: Option<&Arc<LazyTimerService>>,
    ui: Option<&Arc<ScopedUiService>>,
) {
    router.rollback_staged_generation();
    router.leases().revoke_generation(generation);
    if let Some(timer) = timer {
        timer.cancel_generation(generation);
    }
    if let Some(ui) = ui {
        ui.discard_generation(generation);
    }
}

fn spawn_async_teardown(
    generation: u64,
    adapters: Vec<Box<dyn AdapterGeneration>>,
    jobs: Option<Arc<ScopedJobService>>,
    reload_guard: Option<OwnedMutexGuard<()>>,
    grace: Duration,
) {
    if (!adapters.is_empty() || jobs.is_some())
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            // Keep the reload mutex held until candidate adapter shutdown and
            // candidate job cancellation complete so no subsequent reload can
            // overlap teardown.
            let _guard = reload_guard;
            for candidate in &adapters {
                let _ = candidate.shutdown(grace).await;
            }
            if let Some(jobs) = jobs {
                let _ = jobs.cancel_generation_records(generation).await;
            }
        });
    }
}

/// Cancellation-safety guard held across candidate adapter load awaits in
/// `prepare_reload_inner`. If the prepare future is dropped mid-await, its
/// `Drop` backstop rolls back staged router/UI/leases/timers and holds the
/// reload lock while asynchronously shutting down already-loaded adapters.
struct StagingRollbackGuard {
    reload_guard: Option<OwnedMutexGuard<()>>,
    generation: u64,
    adapters: Vec<Box<dyn AdapterGeneration>>,
    router: Arc<ScopedServiceRouter>,
    ui: Option<Arc<ScopedUiService>>,
    jobs: Option<Arc<ScopedJobService>>,
    timer: Option<Arc<LazyTimerService>>,
    shutdown_grace: Duration,
    armed: bool,
}

impl Drop for StagingRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        rollback_staged_sync(
            self.generation,
            &self.router,
            self.timer.as_ref(),
            self.ui.as_ref(),
        );
        spawn_async_teardown(
            self.generation,
            std::mem::take(&mut self.adapters),
            self.jobs.clone(),
            self.reload_guard.take(),
            self.shutdown_grace,
        );
    }
}

/// Staged candidate extension generation produced by
/// [`CompositeExtensionHost::prepare_reload`].
///
/// The outgoing generation remains live and serves all traffic while the host
/// validates candidate resources, providers, and rebuild hooks against this
/// staged generation. Finish the transaction with either
/// [`CompositeExtensionHost::commit_reload`] or
/// [`CompositeExtensionHost::abort_reload`].
pub struct PreparedReload {
    reload_guard: Option<OwnedMutexGuard<()>>,
    generation: u64,
    scope: AbiExecutionScope,
    reason: SessionStartReason,
    candidate_host_capabilities: Option<BTreeSet<String>>,
    adapters: Vec<Box<dyn AdapterGeneration>>,
    contributions: ExtensionContributionSet,
    effective_grants: BTreeMap<String, GrantedCapabilities>,
    preview: AdapterPreview,
    load_errors: Vec<ExtensionLoadError>,
    spec_by_id: HashMap<String, ExtensionLoadSpec>,
    router: Arc<ScopedServiceRouter>,
    ui: Option<Arc<ScopedUiService>>,
    jobs: Option<Arc<ScopedJobService>>,
    timer: Option<Arc<LazyTimerService>>,
    shutdown_grace: Duration,
    armed: bool,
}

impl PreparedReload {
    /// Candidate generation number that will become active if committed.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Candidate extension contributions staged for this reload.
    pub fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    /// Per-extension effective capability grants staged for this reload.
    pub fn effective_grants(&self) -> &BTreeMap<String, GrantedCapabilities> {
        &self.effective_grants
    }

    /// Aggregated preview report produced during prepare.
    pub fn preview_reports(&self) -> &AdapterPreview {
        &self.preview
    }

    /// Non-fatal per-extension load errors recorded while loading the candidate
    /// generation.
    pub fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
    }

    /// Candidate host capabilities staged for this reload, when overridden.
    pub fn candidate_host_capabilities(&self) -> Option<&BTreeSet<String>> {
        self.candidate_host_capabilities.as_ref()
    }

    /// Scoped candidate contributions bound to `scope`.
    pub fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let mut combined = ExtensionContributionSet::new();
        for adapter in &self.adapters {
            combined.merge(adapter.scoped_contributions(scope.clone()));
        }
        combined
    }
}

impl Drop for PreparedReload {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        rollback_staged_sync(
            self.generation,
            &self.router,
            self.timer.as_ref(),
            self.ui.as_ref(),
        );
        spawn_async_teardown(
            self.generation,
            std::mem::take(&mut self.adapters),
            self.jobs.clone(),
            self.reload_guard.take(),
            self.shutdown_grace,
        );
    }
}

impl CompositeExtensionHost {
    /// Stages a candidate generation without mutating the live active
    /// generation, live host capabilities, or live UI descriptors.
    pub async fn prepare_reload(
        &self,
        source: &dyn ExtensionSource,
        scope: &AbiExecutionScope,
        candidate_host_caps: Option<HostCapabilities>,
    ) -> Result<PreparedReload, LoomError> {
        self.prepare_reload_for_reason(
            source,
            scope,
            candidate_host_caps,
            SessionStartReason::Reload,
        )
        .await
    }

    /// Like [`Self::prepare_reload`] with an explicit [`SessionStartReason`]
    /// dispatched on commit.
    pub async fn prepare_reload_for_reason(
        &self,
        source: &dyn ExtensionSource,
        scope: &AbiExecutionScope,
        candidate_host_caps: Option<HostCapabilities>,
        reason: SessionStartReason,
    ) -> Result<PreparedReload, LoomError> {
        self.prepare_reload_inner(source, scope, candidate_host_caps, reason, None)
            .await
    }

    /// Like [`Self::prepare_reload_for_reason`], evaluating `preview_validator`
    /// once on the aggregated preview report before loading candidate adapters.
    pub async fn prepare_reload_with_validator<F>(
        &self,
        source: &dyn ExtensionSource,
        scope: &AbiExecutionScope,
        candidate_host_caps: Option<HostCapabilities>,
        reason: SessionStartReason,
        preview_validator: F,
    ) -> Result<PreparedReload, LoomError>
    where
        F: Fn(&AdapterPreview) -> Result<(), LoomError> + Sync,
    {
        self.prepare_reload_inner(
            source,
            scope,
            candidate_host_caps,
            reason,
            Some(&preview_validator),
        )
        .await
    }

    async fn prepare_reload_inner(
        &self,
        source: &dyn ExtensionSource,
        scope: &AbiExecutionScope,
        candidate_host_caps: Option<HostCapabilities>,
        reason: SessionStartReason,
        preview_validator: Option<PreviewValidator<'_>>,
    ) -> Result<PreparedReload, LoomError> {
        let reload_guard = self.reload_lock.clone().lock_owned().await;

        // Discover, partition, and preview ONCE while outgoing stays active.
        let discovered = source.discover().await?;
        let spec_by_id: HashMap<String, ExtensionLoadSpec> = discovered
            .iter()
            .map(|spec| (spec.id.clone(), spec.clone()))
            .collect();
        let staged_host_caps: Option<BTreeSet<String>> =
            candidate_host_caps.map(|caps| caps.tokens().iter().map(str::to_string).collect());
        let effective_host_caps = match &staged_host_caps {
            Some(caps) => caps.clone(),
            None => self.host_capabilities(),
        };
        let partitioned = self.partition_and_validate(discovered, &effective_host_caps);
        let mut combined_preview = AdapterPreview {
            contributions: ExtensionContributionSet::new(),
            load_errors: partitioned.errors.clone(),
        };
        for (runtime_kind, specs) in &partitioned.partitions {
            let adapter = &self.adapters[runtime_kind];
            let preview = adapter.preview(specs, &effective_host_caps).await?;
            combined_preview.contributions.merge(preview.contributions);
            combined_preview.load_errors.extend(preview.load_errors);
        }
        self.reload_policy.validate_preview(&combined_preview)?;
        if let Some(validator) = preview_validator {
            validator(&combined_preview)?;
        }

        // Monotonic generation allocation ensures an aborted or dropped
        // candidate generation number is never reused by a later reload.
        let next_generation = self.allocate_generation();

        // Stage router grants and UI isolation alongside the still-active
        // outgoing generation so top-level setup calls target `next_generation`
        // without touching live state.
        self.router
            .stage_generation(next_generation, partitioned.candidate_grants.clone());
        if let Some(ui) = &self.ui {
            ui.stage_generation(next_generation);
        }

        let mut staging = StagingRollbackGuard {
            reload_guard: Some(reload_guard),
            generation: next_generation,
            adapters: Vec::new(),
            router: self.router.clone(),
            ui: self.ui.clone(),
            jobs: self.jobs.clone(),
            timer: self.timer.clone(),
            shutdown_grace: self.shutdown_grace,
            armed: true,
        };

        let mut new_contributions = ExtensionContributionSet::new();
        let mut new_errors = partitioned.errors;
        for (runtime_kind, specs) in &partitioned.partitions {
            let adapter = &self.adapters[runtime_kind];
            let loaded = match adapter
                .load_generation_with_scope(
                    next_generation,
                    specs,
                    &effective_host_caps,
                    self.router.clone(),
                    scope,
                )
                .await
            {
                Ok(loaded) => loaded,
                Err(err) => {
                    staging.armed = false;
                    let adapters = std::mem::take(&mut staging.adapters);
                    self.cleanup_failed_candidate(next_generation, &adapters)
                        .await;
                    return Err(err);
                }
            };
            new_contributions.merge(loaded.contributions().clone());
            new_errors.extend(loaded.load_errors().iter().cloned());
            staging.adapters.push(loaded);
        }

        let candidate_preview = AdapterPreview {
            contributions: new_contributions.clone(),
            load_errors: new_errors.clone(),
        };
        if let Err(err) = self.reload_policy.validate_preview(&candidate_preview) {
            staging.armed = false;
            let adapters = std::mem::take(&mut staging.adapters);
            self.cleanup_failed_candidate(next_generation, &adapters)
                .await;
            return Err(err);
        }

        let mut effective_grants = BTreeMap::new();
        for entry in &new_contributions.entries {
            let grants = partitioned
                .candidate_grants
                .get(&entry.extension_id)
                .cloned()
                .unwrap_or_default();
            effective_grants.insert(entry.extension_id.clone(), grants);
        }

        staging.armed = false;
        let reload_guard = staging.reload_guard.take();
        let new_adapters = std::mem::take(&mut staging.adapters);

        Ok(PreparedReload {
            reload_guard,
            generation: next_generation,
            scope: scope.clone(),
            reason,
            candidate_host_capabilities: staged_host_caps,
            adapters: new_adapters,
            contributions: new_contributions,
            effective_grants,
            preview: combined_preview,
            load_errors: new_errors,
            spec_by_id,
            router: self.router.clone(),
            ui: self.ui.clone(),
            jobs: self.jobs.clone(),
            timer: self.timer.clone(),
            shutdown_grace: self.shutdown_grace,
            armed: true,
        })
    }

    async fn cleanup_failed_candidate(
        &self,
        generation: u64,
        candidates: &[Box<dyn AdapterGeneration>],
    ) {
        for candidate in candidates {
            if let Err(err) = candidate.shutdown(self.shutdown_grace).await {
                warn!(
                    generation,
                    error = %err.message,
                    "candidate adapter shutdown failed during reload cleanup"
                );
            }
        }
        rollback_staged_sync(
            generation,
            &self.router,
            self.timer.as_ref(),
            self.ui.as_ref(),
        );
        if let Some(jobs) = &self.jobs {
            let _ = jobs.cancel_generation_records(generation).await;
        }
    }

    /// Commits a [`PreparedReload`]: quiesces the outgoing generation, promotes
    /// staged UI descriptors and host capabilities, atomically swaps router
    /// grants and active snapshot, and dispatches `SessionStart`.
    pub async fn commit_reload(
        &self,
        mut prepared: PreparedReload,
    ) -> Result<ReloadReport, LoomError> {
        prepared.armed = false;
        let outgoing = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();

        let cancelled_jobs = if outgoing.generation > 0 {
            self.quiesce_generation(&outgoing, &prepared.scope, SessionShutdownReason::Reload)
                .await
        } else {
            Vec::new()
        };
        if outgoing.generation > 0 {
            self.router.leases().revoke_generation(outgoing.generation);
        }

        let next_generation = prepared.generation;
        if let Some(ui) = &self.ui {
            ui.commit_generation_with_broker(next_generation).await;
        }
        if let Some(caps) = prepared.candidate_host_capabilities.take() {
            self.set_host_capabilities(caps);
        }

        let loaded_extension_ids: Vec<String> = prepared
            .contributions
            .entries
            .iter()
            .map(|entry| entry.extension_id.clone())
            .collect();
        let committed_grants: HashMap<String, BTreeSet<String>> = prepared
            .effective_grants
            .iter()
            .map(|(id, grants)| (id.clone(), grants.clone()))
            .collect();
        let extension_infos = build_extension_infos(
            &prepared.spec_by_id,
            &prepared.contributions,
            &committed_grants,
            &prepared.load_errors,
        );

        let load_errors = std::mem::take(&mut prepared.load_errors);
        let new_active = Arc::new(ActiveGeneration {
            generation: next_generation,
            adapters: std::mem::take(&mut prepared.adapters),
            contributions: std::mem::take(&mut prepared.contributions),
            effective_grants: std::mem::take(&mut prepared.effective_grants),
            load_errors: load_errors.clone(),
            extension_infos,
        });

        // Commit router grants and active snapshot before SessionStart so
        // handlers invoked during SessionStart observe the live generation.
        self.router
            .sync_generation(next_generation, committed_grants);
        *self.active.write().expect("composite active lock poisoned") = new_active.clone();

        for adapter in &new_active.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleEvent::SessionStart {
                        reason: prepared.reason,
                        session_id: Some(prepared.scope.session_id.clone()),
                    },
                    prepared.scope.clone(),
                )
                .await
            {
                warn!(
                    generation = next_generation,
                    error = %err.message,
                    "adapter session_start dispatch failed"
                );
            }
        }
        if !cancelled_jobs.is_empty()
            && let Some(jobs) = &self.jobs
        {
            jobs.notify_cancelled_records(cancelled_jobs).await;
        }

        Ok(ReloadReport {
            generation: next_generation,
            loaded_extension_ids,
            load_errors,
        })
    }

    /// Aborts a [`PreparedReload`]: shuts down candidate adapters, revokes
    /// staged router grants and call leases, cancels candidate jobs/timers, and
    /// discards staged UI state without mutating the live generation.
    pub async fn abort_reload(&self, mut prepared: PreparedReload) {
        prepared.armed = false;
        let adapters = std::mem::take(&mut prepared.adapters);
        self.cleanup_failed_candidate(prepared.generation, &adapters)
            .await;
    }
}
