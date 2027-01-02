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
    ExtensionLoadError, ExtensionLoadSpec, ExtensionMetadataView, HostCapabilities,
    LifecycleDispatchRequest, LifecycleEvent, LoadGenerationRequest, ScopedContributionsRequest,
    SessionShutdownReason, SessionStartReason,
};
use tokio::sync::OwnedMutexGuard;
use tracing::warn;

use crate::composite::{
    ActiveGeneration, CompositeExtensionHost, ExtensionSource, ReloadReport, ScopedContributions,
    build_extension_infos,
};
use crate::hook_guard::{
    validate_contribution_capabilities, wrap_contribution_hooks, wrap_contribution_middlewares,
};
use crate::participant::{GenerationCommitContext, GenerationParticipant};
use crate::router::ScopedServiceRouter;

/// Effective capability token set granted to a loaded extension instance.
pub type GrantedCapabilities = BTreeSet<String>;

type PreviewValidator<'a> = &'a (dyn Fn(&AdapterPreview) -> Result<(), LoomError> + Sync);

fn rollback_staged_sync(
    generation: u64,
    router: &ScopedServiceRouter,
    participants: &[Arc<dyn GenerationParticipant>],
) {
    router.rollback_staged_generation();
    router.leases().revoke_generation(generation);
    for participant in participants {
        participant.on_rollback_sync(generation);
    }
}

fn spawn_async_teardown(
    generation: u64,
    adapters: Vec<Box<dyn AdapterGeneration>>,
    participants: Vec<Arc<dyn GenerationParticipant>>,
    reload_guard: Option<OwnedMutexGuard<()>>,
    grace: Duration,
) {
    if (!adapters.is_empty() || !participants.is_empty())
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            // Keep the reload mutex held until candidate adapter shutdown and
            // async participant rollback complete so no subsequent reload can
            // overlap teardown.
            let _guard = reload_guard;
            for candidate in &adapters {
                let _ = candidate.shutdown(grace).await;
            }
            for participant in &participants {
                participant.on_rollback_async(generation, grace).await;
            }
        });
    }
}

/// Cancellation-safety guard held across candidate adapter load awaits in
/// `prepare_reload_inner`. If the prepare future is dropped mid-await, its
/// `Drop` backstop rolls back staged router/leases/participants and holds the
/// reload lock while asynchronously shutting down already-loaded adapters.
struct StagingRollbackGuard {
    reload_guard: Option<OwnedMutexGuard<()>>,
    generation: u64,
    adapters: Vec<Box<dyn AdapterGeneration>>,
    router: Arc<ScopedServiceRouter>,
    participants: Vec<Arc<dyn GenerationParticipant>>,
    shutdown_grace: Duration,
    armed: bool,
}

impl Drop for StagingRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        rollback_staged_sync(self.generation, &self.router, &self.participants);
        spawn_async_teardown(
            self.generation,
            std::mem::take(&mut self.adapters),
            self.participants.clone(),
            self.reload_guard.take(),
            self.shutdown_grace,
        );
    }
}

/// Candidate extension generation produced by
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
    rejected_extension_ids: BTreeSet<String>,
    preview: AdapterPreview,
    load_errors: Vec<ExtensionLoadError>,
    spec_by_id: HashMap<String, ExtensionLoadSpec>,
    router: Arc<ScopedServiceRouter>,
    participants: Vec<Arc<dyn GenerationParticipant>>,
    shutdown_grace: Duration,
    armed: bool,
}

fn filter_accepted_contributions(
    set: &mut ExtensionContributionSet,
    effective_grants: &BTreeMap<String, GrantedCapabilities>,
    rejected_ids: &BTreeSet<String>,
) {
    set.entries.retain(|entry| {
        if rejected_ids.contains(&entry.extension_id) {
            return false;
        }
        if effective_grants.contains_key(&entry.extension_id) {
            return true;
        }
        // Test and adapter wrappers may stamp synthetic scoped entries with
        // the owning accepted extension's origin id.
        entry
            .origin
            .id()
            .is_some_and(|id| !rejected_ids.contains(id) && effective_grants.contains_key(id))
    });
}

/// Retains only accepted extension contributions and wraps every hook and
/// middleware with its runtime point filter so undeclared points cannot run.
pub(crate) fn finalize_accepted_contributions(
    set: &mut ExtensionContributionSet,
    effective_grants: &BTreeMap<String, GrantedCapabilities>,
    rejected_ids: &BTreeSet<String>,
) {
    filter_accepted_contributions(set, effective_grants, rejected_ids);
    for entry in &mut set.entries {
        wrap_contribution_hooks(entry);
        wrap_contribution_middlewares(entry);
    }
}

impl PreparedReload {
    /// Candidate generation number that will become active if committed.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Candidate extension metadata staged for this reload (non-executable).
    pub fn metadata(&self) -> ExtensionMetadataView {
        self.contributions.metadata_view()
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

    /// Scoped candidate contributions bound to `scope` with RAII lease guards
    /// that revoke automatically when the returned [`ScopedContributions`] drops.
    pub fn scoped_contributions_guarded(&self, scope: AbiExecutionScope) -> ScopedContributions {
        let (guards, leases) = crate::composite::mint_guarded_leases_with_router(
            &self.router,
            self.generation,
            self.effective_grants.keys(),
            &scope,
            "prepared_scoped_contributions",
        );
        let mut combined = ExtensionContributionSet::new();
        for adapter in &self.adapters {
            combined.merge(adapter.scoped_contributions(
                ScopedContributionsRequest::new(scope.clone()).with_leases(leases.clone()),
            ));
        }
        finalize_accepted_contributions(
            &mut combined,
            &self.effective_grants,
            &self.rejected_extension_ids,
        );
        ScopedContributions {
            contributions: combined,
            _guards: Arc::new(guards),
        }
    }
}

impl Drop for PreparedReload {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        rollback_staged_sync(self.generation, &self.router, &self.participants);
        spawn_async_teardown(
            self.generation,
            std::mem::take(&mut self.adapters),
            self.participants.clone(),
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

        // Discover and partition ONCE while outgoing stays active.
        // Avoid calling `adapter.preview(...)` before `load_generation`
        // so scripting VMs and RPC subprocesses are spawned once per reload.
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
        let preflight_preview = AdapterPreview {
            contributions: ExtensionContributionSet::new(),
            load_errors: partitioned.errors.clone(),
        };
        self.reload_policy.validate_preview(&preflight_preview)?;
        if preflight_preview.has_errors()
            && let Some(validator) = preview_validator
        {
            validator(&preflight_preview)?;
        }

        // Monotonic generation allocation ensures an aborted or dropped
        // candidate generation number is never reused by a later reload.
        let next_generation = self.allocate_generation();

        // Stage router grants and UI isolation alongside the still-active
        // outgoing generation so top-level setup calls target `next_generation`
        // without touching live state.
        self.router
            .stage_generation(next_generation, partitioned.candidate_grants.clone());
        for participant in &self.participants {
            participant.on_stage(next_generation);
        }

        let mut staging = StagingRollbackGuard {
            reload_guard: Some(reload_guard),
            generation: next_generation,
            adapters: Vec::new(),
            router: self.router.clone(),
            participants: self.participants.clone(),
            shutdown_grace: self.shutdown_grace,
            armed: true,
        };

        let mut new_contributions = ExtensionContributionSet::new();
        let mut new_errors = partitioned.errors;
        let mut adapter_extension_ids: Vec<BTreeSet<String>> =
            Vec::with_capacity(partitioned.partitions.len());
        let mut entry_runtime_kinds: HashMap<String, String> = HashMap::new();
        for (runtime_kind, specs) in &partitioned.partitions {
            let adapter = &self.adapters[runtime_kind];
            let spec_ids: Vec<String> = specs.iter().map(|spec| spec.id.clone()).collect();
            let (_setup_guards, setup_leases) =
                self.mint_guarded_leases(next_generation, spec_ids.iter(), scope, "load_setup");
            let loaded = match adapter
                .load_generation(
                    LoadGenerationRequest::new(
                        next_generation,
                        specs.clone(),
                        effective_host_caps.clone(),
                        self.router.clone(),
                    )
                    .with_scope(scope.clone())
                    .with_leases(setup_leases),
                )
                .await
            {
                Ok(loaded) => loaded,
                Err(err) => {
                    self.cleanup_failed_candidate(next_generation, &staging.adapters)
                        .await;
                    staging.adapters.clear();
                    staging.armed = false;
                    return Err(err);
                }
            };
            let ext_ids: BTreeSet<String> = loaded
                .contributions()
                .entries
                .iter()
                .map(|entry| {
                    entry_runtime_kinds.insert(entry.extension_id.clone(), runtime_kind.clone());
                    entry.extension_id.clone()
                })
                .collect();
            new_contributions.merge(loaded.contributions().clone());
            new_errors.extend(loaded.load_errors().iter().cloned());
            adapter_extension_ids.push(ext_ids);
            staging.adapters.push(loaded);
        }

        // Enforce all contribution capabilities, data-plane hook capabilities,
        // custom point registry/capability rules, and adapter support-matrix
        // rules centrally across all adapters.
        let custom_points_snapshot = self.custom_points_snapshot();
        let mut validated_entries = Vec::with_capacity(new_contributions.entries.len());
        let mut rejected_extension_ids = BTreeSet::new();
        for mut entry in new_contributions.entries.drain(..) {
            let runtime_kind = entry_runtime_kinds
                .get(&entry.extension_id)
                .cloned()
                .or_else(|| {
                    spec_by_id
                        .get(&entry.extension_id)
                        .and_then(|spec| {
                            spec.manifest
                                .runtime
                                .as_deref()
                                .or(self.default_runtime.as_deref())
                        })
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| "unknown".to_string());
            let support_matrix = self
                .adapters
                .get(&runtime_kind)
                .map(|adapter| adapter.support_matrix())
                .unwrap_or_default();
            let empty_grants = BTreeSet::new();
            let grants = partitioned
                .candidate_grants
                .get(&entry.extension_id)
                .unwrap_or(&empty_grants);
            if let Err(err) = validate_contribution_capabilities(
                &entry.extension_id,
                &runtime_kind,
                &entry,
                grants,
                &support_matrix,
            )
            .and_then(|()| {
                crate::custom_points::validate_custom_point_registry(
                    &entry.extension_id,
                    &runtime_kind,
                    &entry,
                    grants,
                    &support_matrix,
                    &custom_points_snapshot,
                )
            }) {
                rejected_extension_ids.insert(entry.extension_id.clone());
                new_errors.push(err);
                continue;
            }
            wrap_contribution_hooks(&mut entry);
            wrap_contribution_middlewares(&mut entry);
            validated_entries.push(entry);
        }
        new_contributions.entries = validated_entries;

        let candidate_preview = AdapterPreview {
            contributions: new_contributions.clone(),
            load_errors: new_errors.clone(),
        };
        if let Err(err) = self.reload_policy.validate_preview(&candidate_preview) {
            self.cleanup_failed_candidate(next_generation, &staging.adapters)
                .await;
            staging.adapters.clear();
            staging.armed = false;
            return Err(err);
        }
        if let Some(validator) = preview_validator
            && let Err(err) = validator(&candidate_preview)
        {
            self.cleanup_failed_candidate(next_generation, &staging.adapters)
                .await;
            staging.adapters.clear();
            staging.armed = false;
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

        let mut is_rejected = vec![false; staging.adapters.len()];
        let mut evict_sets = Vec::with_capacity(staging.adapters.len());
        for (idx, (adapter, ext_ids)) in staging
            .adapters
            .iter()
            .zip(adapter_extension_ids)
            .enumerate()
        {
            let rejected_ids: BTreeSet<String> = ext_ids
                .into_iter()
                .filter(|id| !effective_grants.contains_key(id))
                .collect();
            let remaining_any = adapter
                .contributions()
                .entries
                .iter()
                .any(|entry| effective_grants.contains_key(&entry.extension_id));
            is_rejected[idx] = !remaining_any && !rejected_ids.is_empty();
            evict_sets.push(rejected_ids);
        }
        // Keep every unprocessed, retained, and un-shut-down rejected adapter
        // inside `staging.adapters` across all awaits so cancelling this future
        // triggers `StagingRollbackGuard::drop` to shut them all down.
        for (idx, rejected_ids) in evict_sets.iter().enumerate() {
            if !is_rejected[idx]
                && !rejected_ids.is_empty()
                && let Err(err) = staging.adapters[idx]
                    .evict_extensions(rejected_ids, self.shutdown_grace)
                    .await
            {
                warn!(
                    generation = next_generation,
                    error = %err.message,
                    "evicting rejected extensions from mixed adapter failed"
                );
            }
        }
        let mut idx = 0usize;
        while idx < staging.adapters.len() {
            if is_rejected[idx] {
                if let Err(err) = staging.adapters[idx].shutdown(self.shutdown_grace).await {
                    warn!(
                        generation = next_generation,
                        error = %err.message,
                        "rejected adapter generation shutdown failed"
                    );
                }
                staging.adapters.remove(idx);
                is_rejected.remove(idx);
            } else {
                idx += 1;
            }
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
            rejected_extension_ids,
            preview: candidate_preview,
            load_errors: new_errors,
            spec_by_id,
            router: self.router.clone(),
            participants: self.participants.clone(),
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
        rollback_staged_sync(generation, &self.router, &self.participants);
        for participant in &self.participants {
            participant
                .on_rollback_async(generation, self.shutdown_grace)
                .await;
        }
    }

    /// Commits a [`PreparedReload`]: dispatches `SessionShutdown` and runs
    /// participant `on_quiesce` while `prepared` stays armed (leaving outgoing
    /// adapters alive), synchronously promotes staged participants/host
    /// capabilities and atomically swaps router grants + active snapshot,
    /// disarms `prepared`, and then shuts down outgoing adapters, runs
    /// post-commit plans, and dispatches `SessionStart`.
    pub async fn commit_reload(
        &self,
        mut prepared: PreparedReload,
    ) -> Result<ReloadReport, LoomError> {
        let outgoing = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();

        let quiesce_states = if outgoing.generation > 0 {
            self.dispatch_session_shutdown(
                &outgoing,
                &prepared.scope,
                SessionShutdownReason::Reload,
            )
            .await;
            self.quiesce_participants(&outgoing, SessionShutdownReason::Reload)
                .await
        } else {
            Vec::new()
        };

        let next_generation = prepared.generation;
        let outgoing_generation = (outgoing.generation > 0).then_some(outgoing.generation);
        // Run the entire in-memory commit synchronously with zero `.await` points
        // before destructive outgoing adapter shutdown or async post-commit/broker
        // notifications so pre-commit cancellation rolls back `prepared` without
        // shutting down the live outgoing adapters.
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

        let adapters = std::mem::take(&mut prepared.adapters);
        let effective_grants = std::mem::take(&mut prepared.effective_grants);
        let rejected_extension_ids = std::mem::take(&mut prepared.rejected_extension_ids);
        let contributions = std::mem::take(&mut prepared.contributions);
        let load_errors = std::mem::take(&mut prepared.load_errors);
        let new_active = Arc::new(ActiveGeneration {
            generation: next_generation,
            adapters,
            contributions,
            effective_grants,
            rejected_extension_ids,
            load_errors: load_errors.clone(),
            extension_infos,
            fired_once_custom_points: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            rpc_seq: std::sync::atomic::AtomicU64::new(1),
        });

        // Commit all participants, router grants, and the active snapshot
        // synchronously before outgoing teardown/post-commit/SessionStart awaits
        // so handlers observe the live generation with no split-brain window.
        let commit_ctx = GenerationCommitContext {
            outgoing_generation,
            new_generation: next_generation,
            contributions: &new_active.contributions,
        };
        let mut post_commit_plans = Vec::new();
        for participant in &self.participants {
            if let Some(plan) = participant.on_commit_sync(&commit_ctx) {
                post_commit_plans.push((participant.clone(), plan));
            }
        }
        self.router
            .sync_generation(next_generation, committed_grants);
        if outgoing.generation > 0 {
            self.router.leases().revoke_generation(outgoing.generation);
        }
        *self.active.write().expect("composite active lock poisoned") = new_active.clone();
        prepared.armed = false;

        if outgoing.generation > 0 {
            self.shutdown_adapters(&outgoing).await;
        }

        for (participant, plan) in post_commit_plans {
            participant.on_post_commit(plan).await;
        }

        let (start_guards, start_leases) = self.mint_guarded_leases(
            next_generation,
            new_active.effective_grants.keys(),
            &prepared.scope,
            "session_start",
        );
        let shared_start_guards = crate::composite::share_lease_guards(start_guards);
        for adapter in &new_active.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleDispatchRequest::new(
                        LifecycleEvent::SessionStart {
                            reason: prepared.reason,
                            session_id: Some(prepared.scope.session_id.clone()),
                        },
                        prepared.scope.clone(),
                    )
                    .with_leases(start_leases.clone())
                    .with_lease_guards(shared_start_guards.clone()),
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
        for (participant, state) in quiesce_states {
            participant.on_after_activate(state).await;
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
        self.cleanup_failed_candidate(prepared.generation, &prepared.adapters)
            .await;
        prepared.adapters.clear();
        prepared.armed = false;
    }
}
