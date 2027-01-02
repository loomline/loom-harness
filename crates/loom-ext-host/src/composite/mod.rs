//! Multi-runtime extension host with 3-phase atomic load/reload.
//!
//! Composes multiple [`RuntimeAdapter`] implementations (native Rust, scripting
//! VMs, out-of-process RPC, or custom runtimes) under a single monotonic
//! generation clock, a single [`ScopedServiceRouter`], and a uniform set of
//! [`GenerationParticipant`] services.

mod builder;
mod dispatch;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, AdapterPreview, BusService, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, ExtensionMetadataView, ExtensionRuntimeInfo,
    LifecycleDispatchRequest, LifecycleEvent, RuntimeAdapter, SessionMutation,
    SessionShutdownReason, SessionStartReason, check_session_mutation,
};
use tokio::sync::Mutex;
use tracing::warn;

pub use builder::CompositeHostBuilder;
pub(crate) use dispatch::{
    build_extension_infos, dispatch_bus_to_generation, mint_guarded_leases_with_router,
    share_lease_guards,
};

use crate::participant::{GenerationCommitContext, GenerationParticipant, ParticipantState};
use crate::reload::GrantedCapabilities;
use crate::router::ScopedServiceRouter;
use crate::services::admission::DefaultInputAdmissionService;
use crate::services::jobs::ScopedJobService;
use crate::services::timer::LazyTimerService;
use crate::services::ui::ScopedUiService;

pub(crate) const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Discovers extension load specifications for a host load or reload cycle.
#[async_trait]
pub trait ExtensionSource: Send + Sync {
    async fn discover(&self) -> Result<Vec<ExtensionLoadSpec>, LoomError>;
}

/// Simple in-memory [`ExtensionSource`] backed by a static list of specs.
#[derive(Clone, Default)]
pub struct InMemoryExtensionSource {
    specs: Vec<ExtensionLoadSpec>,
}

impl InMemoryExtensionSource {
    pub fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self { specs }
    }
}

#[async_trait]
impl ExtensionSource for InMemoryExtensionSource {
    async fn discover(&self) -> Result<Vec<ExtensionLoadSpec>, LoomError> {
        Ok(self.specs.clone())
    }
}

/// Policy evaluated against the aggregated preview before mutating live state.
pub trait ReloadPolicy: Send + Sync {
    fn validate_preview(&self, preview: &AdapterPreview) -> Result<(), LoomError>;
}

/// Default policy that allows partial loads while surfacing per-extension errors.
#[derive(Debug, Default)]
pub struct AllowAllReloadPolicy;

impl ReloadPolicy for AllowAllReloadPolicy {
    fn validate_preview(&self, _preview: &AdapterPreview) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Strict policy that aborts load/reload if any extension failed preview.
#[derive(Debug, Default)]
pub struct FailOnAnyErrorPolicy;

impl ReloadPolicy for FailOnAnyErrorPolicy {
    fn validate_preview(&self, preview: &AdapterPreview) -> Result<(), LoomError> {
        if let Some(first) = preview.load_errors.first() {
            return Err(LoomError::config(format!(
                "extension preview failed for `{}` ({}): {}",
                first.extension_id, first.runtime_kind, first.message
            )));
        }
        Ok(())
    }
}

/// Summary returned by [`CompositeExtensionHost::load`] and [`CompositeExtensionHost::reload`].
#[derive(Debug, Clone)]
pub struct ReloadReport {
    pub generation: u64,
    pub loaded_extension_ids: Vec<String>,
    pub load_errors: Vec<ExtensionLoadError>,
}

/// Scoped contributions paired with RAII guards that revoke the call leases
/// bound to them when the last clone drops.
#[derive(Clone)]
pub struct ScopedContributions {
    pub(crate) contributions: ExtensionContributionSet,
    pub(crate) _guards: Arc<Vec<crate::lease::CallLeaseGuard>>,
}

impl ScopedContributions {
    pub fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }
}

pub(crate) struct ActiveGeneration {
    pub(crate) generation: u64,
    pub(crate) adapters: Vec<Box<dyn AdapterGeneration>>,
    pub(crate) contributions: ExtensionContributionSet,
    pub(crate) effective_grants: BTreeMap<String, GrantedCapabilities>,
    pub(crate) rejected_extension_ids: BTreeSet<String>,
    pub(crate) load_errors: Vec<ExtensionLoadError>,
    pub(crate) extension_infos: Vec<ExtensionRuntimeInfo>,
    pub(crate) fired_once_custom_points: Arc<std::sync::Mutex<BTreeSet<(String, String, usize)>>>,
    pub(crate) rpc_seq: AtomicU64,
}

impl ActiveGeneration {
    pub(crate) fn empty(generation: u64) -> Self {
        Self {
            generation,
            adapters: Vec::new(),
            contributions: ExtensionContributionSet::new(),
            effective_grants: BTreeMap::new(),
            rejected_extension_ids: BTreeSet::new(),
            load_errors: Vec::new(),
            extension_infos: Vec::new(),
            fired_once_custom_points: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            rpc_seq: AtomicU64::new(1),
        }
    }
}

/// Orchestrates multiple runtime adapters under one generation clock and router.
pub struct CompositeExtensionHost {
    pub(crate) adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    pub(crate) default_runtime: Option<String>,
    pub(crate) host_capabilities: RwLock<BTreeSet<String>>,
    pub(crate) custom_points: RwLock<BTreeMap<String, crate::custom_points::CompiledCustomPoint>>,
    pub(crate) router: Arc<ScopedServiceRouter>,
    pub(crate) reload_policy: Arc<dyn ReloadPolicy>,
    pub(crate) participants: Vec<Arc<dyn GenerationParticipant>>,
    pub(crate) bus: Option<Arc<dyn BusService>>,
    pub(crate) jobs: Option<Arc<ScopedJobService>>,
    pub(crate) timer: Option<Arc<LazyTimerService>>,
    pub(crate) ui: Option<Arc<ScopedUiService>>,
    pub(crate) admission: Option<Arc<DefaultInputAdmissionService>>,
    pub(crate) drain_timeout: Duration,
    pub(crate) shutdown_grace: Duration,
    pub(crate) reload_lock: Arc<Mutex<()>>,
    pub(crate) next_generation: AtomicU64,
    pub(crate) active: Arc<RwLock<Arc<ActiveGeneration>>>,
}

impl CompositeExtensionHost {
    pub fn builder() -> CompositeHostBuilder {
        CompositeHostBuilder::new()
    }

    pub(crate) fn allocate_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::AcqRel)
    }

    pub fn current_generation(&self) -> u64 {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .generation
    }

    /// Returns a non-executable metadata projection of the active generation.
    pub fn metadata(&self) -> ExtensionMetadataView {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .contributions
            .metadata_view()
    }

    /// Returns the effective per-extension capability grants for the active
    /// generation.
    pub fn effective_grants(&self) -> BTreeMap<String, GrantedCapabilities> {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .effective_grants
            .clone()
    }

    pub fn load_errors(&self) -> Vec<ExtensionLoadError> {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .load_errors
            .clone()
    }

    pub fn extension_infos(&self) -> Vec<ExtensionRuntimeInfo> {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .extension_infos
            .clone()
    }

    pub fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let mut errors = Vec::new();
        for adapter in &current.adapters {
            errors.extend(adapter.take_runtime_errors());
        }
        errors
    }

    /// Non-destructive snapshot of active load/error records. Unlike
    /// [`Self::take_runtime_errors`], this never drains adapter error queues.
    pub fn runtime_error_summary(&self) -> Vec<ExtensionLoadError> {
        let current = self.active.read().expect("composite active lock poisoned");
        let mut errors = current.load_errors.clone();
        for err in current.adapters.iter().flat_map(|a| a.load_errors()) {
            if !errors.contains(err) {
                errors.push(err.clone());
            }
        }
        errors
    }

    pub async fn check_session_mutation(
        &self,
        mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let scoped = self.scoped_contributions_guarded(scope.clone());
        check_session_mutation(scoped.contributions(), mutation, scope).await
    }

    pub fn host_capabilities(&self) -> BTreeSet<String> {
        self.host_capabilities
            .read()
            .expect("composite host_capabilities lock poisoned")
            .clone()
    }

    pub fn set_host_capabilities(&self, caps: BTreeSet<String>) {
        *self
            .host_capabilities
            .write()
            .expect("composite host_capabilities lock poisoned") = caps;
    }

    pub fn router(&self) -> Arc<ScopedServiceRouter> {
        self.router.clone()
    }

    pub fn bus(&self) -> Option<Arc<dyn BusService>> {
        self.bus.clone()
    }

    pub fn jobs(&self) -> Option<Arc<ScopedJobService>> {
        self.jobs.clone()
    }

    pub fn timer(&self) -> Option<Arc<LazyTimerService>> {
        self.timer.clone()
    }

    pub fn ui(&self) -> Option<Arc<ScopedUiService>> {
        self.ui.clone()
    }

    pub fn admission(&self) -> Option<Arc<DefaultInputAdmissionService>> {
        self.admission.clone()
    }

    /// Initial load wrapper performing the 3-phase pipeline with
    /// [`SessionStartReason::Initial`].
    pub async fn load(
        &self,
        source: &dyn ExtensionSource,
        scope: AbiExecutionScope,
    ) -> Result<ReloadReport, LoomError> {
        self.load_with_reason(source, scope, SessionStartReason::Initial)
            .await
    }

    /// Initial load wrapper performing the 3-phase pipeline with an explicit
    /// [`SessionStartReason`] (for example [`SessionStartReason::Resume`]).
    pub async fn load_with_reason(
        &self,
        source: &dyn ExtensionSource,
        scope: AbiExecutionScope,
        reason: SessionStartReason,
    ) -> Result<ReloadReport, LoomError> {
        self.reload(source, scope, reason).await
    }

    /// Executes the 3-phase atomic reload:
    /// 1. Stage & Preview (fail closed before touching live state)
    /// 2. Quiesce Outgoing (`session_shutdown`, participant quiesce, adapter shutdown)
    /// 3. Commit & Activate (commit generation `N+1` + router grants before `session_start`)
    pub async fn reload(
        &self,
        source: &dyn ExtensionSource,
        scope: AbiExecutionScope,
        reason: SessionStartReason,
    ) -> Result<ReloadReport, LoomError> {
        let prepared = self
            .prepare_reload_for_reason(source, &scope, None, reason)
            .await?;
        self.commit_reload(prepared).await
    }

    /// True only when no turn, wake, pending user input, or active job remains
    /// for `session_id`.
    pub fn is_idle(&self, session_id: &str) -> bool {
        let admission_idle = self
            .admission
            .as_ref()
            .is_none_or(|admission| admission.is_idle(session_id));
        let jobs_idle = self
            .jobs
            .as_ref()
            .is_none_or(|jobs| jobs.active_job_count(session_id) == 0);
        admission_idle && jobs_idle
    }

    /// Dispatches [`LifecycleEvent::AgentSettled`] only if `scope.session_id`
    /// is currently idle. Returns `Ok(true)` if dispatched, `Ok(false)` if skipped.
    pub async fn notify_settled_if_idle(
        &self,
        scope: AbiExecutionScope,
    ) -> Result<bool, LoomError> {
        if !self.is_idle(&scope.session_id) {
            return Ok(false);
        }
        self.dispatch_lifecycle(
            LifecycleEvent::AgentSettled {
                branch: None,
                reason: None,
                error: None,
            },
            scope,
        )
        .await?;
        Ok(true)
    }

    /// Quiesces the active generation and clears router grants.
    pub async fn shutdown(&self, scope: AbiExecutionScope) -> Result<(), LoomError> {
        let _guard = self.reload_lock.lock().await;
        let outgoing = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        if outgoing.generation > 0 {
            let _ = self
                .quiesce_generation(&outgoing, &scope, SessionShutdownReason::Shutdown)
                .await;
            self.router.leases().revoke_generation(outgoing.generation);
        }
        let next_gen = self.allocate_generation();
        let empty_contributions = ExtensionContributionSet::new();
        let commit_ctx = GenerationCommitContext {
            outgoing_generation: (outgoing.generation > 0).then_some(outgoing.generation),
            new_generation: next_gen,
            contributions: &empty_contributions,
        };
        let mut post_commit_plans = Vec::new();
        for participant in &self.participants {
            if let Some(plan) = participant.on_commit_sync(&commit_ctx) {
                post_commit_plans.push((participant.clone(), plan));
            }
        }
        self.router.sync_generation(next_gen, Default::default());
        *self.active.write().expect("composite active lock poisoned") =
            Arc::new(ActiveGeneration::empty(next_gen));
        for (participant, plan) in post_commit_plans {
            participant.on_post_commit(plan).await;
        }
        Ok(())
    }

    pub(crate) async fn quiesce_generation(
        &self,
        outgoing: &ActiveGeneration,
        scope: &AbiExecutionScope,
        reason: SessionShutdownReason,
    ) -> Vec<(Arc<dyn GenerationParticipant>, ParticipantState)> {
        self.dispatch_session_shutdown(outgoing, scope, reason)
            .await;
        let states = self.quiesce_participants(outgoing, reason).await;
        self.shutdown_adapters(outgoing).await;
        states
    }

    pub(crate) async fn dispatch_session_shutdown(
        &self,
        outgoing: &ActiveGeneration,
        scope: &AbiExecutionScope,
        reason: SessionShutdownReason,
    ) {
        let (guards, leases) = self.mint_guarded_leases(
            outgoing.generation,
            outgoing.effective_grants.keys(),
            scope,
            "shutdown",
        );
        let shared_guards = crate::composite::share_lease_guards(guards);
        for adapter in &outgoing.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleDispatchRequest::new(
                        LifecycleEvent::SessionShutdown { reason },
                        scope.clone(),
                    )
                    .with_leases(leases.clone())
                    .with_lease_guards(shared_guards.clone()),
                )
                .await
            {
                warn!(
                    generation = outgoing.generation,
                    error = %err.message,
                    "adapter session_shutdown dispatch failed"
                );
            }
        }
    }

    pub(crate) async fn quiesce_participants(
        &self,
        outgoing: &ActiveGeneration,
        reason: SessionShutdownReason,
    ) -> Vec<(Arc<dyn GenerationParticipant>, ParticipantState)> {
        let mut quiesce_states = Vec::new();
        for participant in &self.participants {
            match reason {
                SessionShutdownReason::Reload => {
                    if let Some(state) = participant
                        .on_quiesce(outgoing.generation, self.drain_timeout)
                        .await
                    {
                        quiesce_states.push((participant.clone(), state));
                    }
                }
                SessionShutdownReason::Shutdown | SessionShutdownReason::Error => {
                    participant
                        .on_shutdown(outgoing.generation, self.shutdown_grace)
                        .await;
                }
            }
        }
        quiesce_states
    }

    pub(crate) async fn shutdown_adapters(&self, outgoing: &ActiveGeneration) {
        for adapter in &outgoing.adapters {
            if let Err(err) = adapter.shutdown(self.shutdown_grace).await {
                warn!(
                    generation = outgoing.generation,
                    error = %err.message,
                    "adapter shutdown failed"
                );
            }
        }
    }
}
