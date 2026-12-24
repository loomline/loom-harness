//! Multi-runtime extension host with 3-phase atomic load/reload.
//!
//! Composes multiple [`RuntimeAdapter`] implementations (native Rust, scripting
//! VMs, out-of-process RPC, or custom runtimes) under a single monotonic
//! generation clock and a single [`ScopedServiceRouter`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, AdapterPreview, BusEnvelope, BusService,
    ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec, ExtensionRuntimeInfo,
    LifecycleEvent, RuntimeAdapter, ServiceHandler, SessionMutation, SessionShutdownReason,
    SessionStartReason, check_session_mutation,
};
use tokio::sync::Mutex;
use tracing::warn;

use crate::router::ScopedServiceRouter;
use crate::services::admission::DefaultInputAdmissionService;
use crate::services::bus::LazyBusService;
use crate::services::jobs::ScopedJobService;
use crate::services::timer::LazyTimerService;
use crate::services::ui::ScopedUiService;

// Local alias avoids unused import churn if loom-ext does not export ReloadTarget.
const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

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

struct ActiveGeneration {
    generation: u64,
    adapters: Vec<Box<dyn AdapterGeneration>>,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    extension_infos: Vec<ExtensionRuntimeInfo>,
}

struct PartitionedSpecs {
    partitions: BTreeMap<String, Vec<ExtensionLoadSpec>>,
    errors: Vec<ExtensionLoadError>,
    candidate_grants: HashMap<String, BTreeSet<String>>,
}

impl ActiveGeneration {
    fn empty(generation: u64) -> Self {
        Self {
            generation,
            adapters: Vec::new(),
            contributions: ExtensionContributionSet::new(),
            load_errors: Vec::new(),
            extension_infos: Vec::new(),
        }
    }
}

/// Builder for [`CompositeExtensionHost`].
pub struct CompositeHostBuilder {
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    default_runtime: Option<String>,
    host_capabilities: BTreeSet<String>,
    router: Arc<ScopedServiceRouter>,
    reload_policy: Arc<dyn ReloadPolicy>,
    bus: Option<Arc<dyn BusService>>,
    lazy_bus: Option<Arc<LazyBusService>>,
    jobs: Option<Arc<ScopedJobService>>,
    timer: Option<Arc<LazyTimerService>>,
    ui: Option<Arc<ScopedUiService>>,
    admission: Option<Arc<DefaultInputAdmissionService>>,
    drain_timeout: Duration,
    shutdown_grace: Duration,
}

impl CompositeHostBuilder {
    pub fn new() -> Self {
        Self {
            adapters: BTreeMap::new(),
            default_runtime: None,
            host_capabilities: BTreeSet::new(),
            router: Arc::new(ScopedServiceRouter::new()),
            reload_policy: Arc::new(AllowAllReloadPolicy),
            bus: None,
            lazy_bus: None,
            jobs: None,
            timer: None,
            ui: None,
            admission: None,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        }
    }

    pub fn with_adapter(mut self, adapter: Arc<dyn RuntimeAdapter>) -> Self {
        let kind = adapter.runtime_kind().to_string();
        self.adapters.insert(kind, adapter);
        self
    }

    pub fn with_default_runtime(mut self, runtime_kind: impl Into<String>) -> Self {
        self.default_runtime = Some(runtime_kind.into());
        self
    }

    pub fn with_capability(mut self, capability: impl Into<String>) -> Self {
        self.host_capabilities.insert(capability.into());
        self
    }

    pub fn with_capabilities<I, S>(mut self, capabilities: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.host_capabilities
            .extend(capabilities.into_iter().map(Into::into));
        self
    }

    pub fn with_router(mut self, router: Arc<ScopedServiceRouter>) -> Self {
        self.router = router;
        self
    }

    pub fn with_service(self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.router.register_service(handler);
        self
    }

    pub fn with_reload_policy(mut self, policy: Arc<dyn ReloadPolicy>) -> Self {
        self.reload_policy = policy;
        self
    }

    /// Attaches a [`LazyBusService`], registers `"bus"` on the router, and
    /// wires its dispatcher to the host's active generation via a weak handle.
    pub fn with_lazy_bus(mut self, bus: Arc<LazyBusService>) -> Self {
        self.router.register_service(bus.clone());
        self.bus = Some(bus.clone());
        self.lazy_bus = Some(bus);
        self
    }

    pub fn with_bus_service(mut self, bus: Arc<dyn BusService>) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Attaches a [`ScopedJobService`], registers `"jobs"` on the router, and
    /// connects its active-generation check to the host's committed generation.
    pub fn with_jobs(mut self, jobs: Arc<ScopedJobService>) -> Self {
        self.router.register_service(jobs.clone());
        self.jobs = Some(jobs);
        self
    }

    /// Attaches a [`LazyTimerService`] and registers `"timer"` on the router.
    /// Active timers for the outgoing generation are cancelled automatically
    /// during generation quiesce.
    pub fn with_timer(mut self, timer: Arc<LazyTimerService>) -> Self {
        self.router.register_service(timer.clone());
        self.timer = Some(timer);
        self
    }

    /// Attaches a [`ScopedUiService`] and registers `"ui"` on the router.
    pub fn with_ui(mut self, ui: Arc<ScopedUiService>) -> Self {
        self.router.register_service(ui.clone());
        self.ui = Some(ui);
        self
    }

    /// Attaches a [`DefaultInputAdmissionService`] and registers
    /// `"input_admission"` on the router.
    pub fn with_admission(mut self, admission: Arc<DefaultInputAdmissionService>) -> Self {
        self.router.register_service(admission.clone());
        self.admission = Some(admission);
        self
    }

    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    pub fn with_shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    pub fn build(self) -> CompositeExtensionHost {
        let active = Arc::new(RwLock::new(Arc::new(ActiveGeneration::empty(0))));
        if let Some(lazy_bus) = &self.lazy_bus {
            let weak_active: Weak<RwLock<Arc<ActiveGeneration>>> = Arc::downgrade(&active);
            lazy_bus.set_dispatcher(Arc::new(move |envelope: BusEnvelope| {
                let weak_active = weak_active.clone();
                Box::pin(async move {
                    let Some(active_lock) = weak_active.upgrade() else {
                        return Ok(());
                    };
                    let current = active_lock
                        .read()
                        .expect("composite active lock poisoned")
                        .clone();
                    if envelope.generation != current.generation {
                        return Ok(());
                    }
                    for adapter in &current.adapters {
                        if let Err(err) = adapter.dispatch_bus(envelope.clone()).await {
                            warn!(
                                generation = current.generation,
                                topic = %envelope.topic,
                                error = %err.message,
                                "adapter bus dispatch failed"
                            );
                        }
                    }
                    Ok(())
                })
            }));
        }
        if let (Some(admission), Some(jobs)) = (&self.admission, &self.jobs) {
            admission.set_job_service(jobs.clone());
        }
        if let Some(jobs) = &self.jobs {
            let weak_active: Weak<RwLock<Arc<ActiveGeneration>>> = Arc::downgrade(&active);
            jobs.set_active_generation_check(Arc::new(
                move |_session_id: &str, generation: u64| {
                    let Some(active_lock) = weak_active.upgrade() else {
                        return false;
                    };
                    let current_gen = active_lock
                        .read()
                        .expect("composite active lock poisoned")
                        .generation;
                    generation > 0 && current_gen == generation
                },
            ));
        }
        CompositeExtensionHost {
            adapters: self.adapters,
            default_runtime: self.default_runtime,
            host_capabilities: RwLock::new(self.host_capabilities),
            router: self.router,
            reload_policy: self.reload_policy,
            bus: self.bus,
            jobs: self.jobs,
            timer: self.timer,
            ui: self.ui,
            admission: self.admission,
            drain_timeout: self.drain_timeout,
            shutdown_grace: self.shutdown_grace,
            reload_lock: Mutex::new(()),
            active,
        }
    }
}

impl Default for CompositeHostBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Orchestrates multiple runtime adapters under one generation clock and router.
pub struct CompositeExtensionHost {
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    default_runtime: Option<String>,
    host_capabilities: RwLock<BTreeSet<String>>,
    router: Arc<ScopedServiceRouter>,
    reload_policy: Arc<dyn ReloadPolicy>,
    bus: Option<Arc<dyn BusService>>,
    jobs: Option<Arc<ScopedJobService>>,
    timer: Option<Arc<LazyTimerService>>,
    ui: Option<Arc<ScopedUiService>>,
    admission: Option<Arc<DefaultInputAdmissionService>>,
    drain_timeout: Duration,
    shutdown_grace: Duration,
    reload_lock: Mutex<()>,
    active: Arc<RwLock<Arc<ActiveGeneration>>>,
}

impl CompositeExtensionHost {
    pub fn builder() -> CompositeHostBuilder {
        CompositeHostBuilder::new()
    }

    pub fn current_generation(&self) -> u64 {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .generation
    }

    pub fn contributions(&self) -> ExtensionContributionSet {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .contributions
            .clone()
    }

    pub fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let mut combined = ExtensionContributionSet::new();
        for adapter in &current.adapters {
            combined.merge(adapter.scoped_contributions(scope.clone()));
        }
        combined
    }

    pub fn set_active_scope(&self, scope: AbiExecutionScope) {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        for adapter in &current.adapters {
            adapter.set_active_scope(scope.clone());
        }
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

    pub async fn check_session_mutation(
        &self,
        mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let contributions = self.contributions();
        check_session_mutation(&contributions, mutation, scope).await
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
        self.reload(source, scope, SessionStartReason::Initial)
            .await
    }

    /// Executes the 3-phase atomic reload:
    /// 1. Stage & Preview (fail closed before touching live state)
    /// 2. Quiesce Outgoing (`session_shutdown`, `bus.drain`, cancel jobs, clear ephemeral UI, shutdown)
    /// 3. Commit & Activate (commit generation `N+1` + router grants BEFORE `session_start`)
    pub async fn reload(
        &self,
        source: &dyn ExtensionSource,
        scope: AbiExecutionScope,
        reason: SessionStartReason,
    ) -> Result<ReloadReport, LoomError> {
        let _guard = self.reload_lock.lock().await;

        // Phase 1: Stage & Preview.
        let discovered = source.discover().await?;
        let spec_by_id: HashMap<String, ExtensionLoadSpec> = discovered
            .iter()
            .map(|spec| (spec.id.clone(), spec.clone()))
            .collect();
        let host_caps = self.host_capabilities();
        let partitioned = self.partition_and_validate(discovered, &host_caps);
        let mut combined_preview = AdapterPreview {
            contributions: ExtensionContributionSet::new(),
            load_errors: partitioned.errors.clone(),
        };
        for (runtime_kind, specs) in &partitioned.partitions {
            let adapter = &self.adapters[runtime_kind];
            let preview = adapter.preview(specs, &host_caps).await?;
            combined_preview.contributions.merge(preview.contributions);
            combined_preview.load_errors.extend(preview.load_errors);
        }
        self.reload_policy.validate_preview(&combined_preview)?;

        let outgoing = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let next_generation = outgoing.generation + 1;

        // Stage candidate grants alongside the still-active outgoing generation
        // so top-level setup calls inside `load_generation_with_scope` target
        // `next_generation` without taking down `outgoing` if loading fails.
        self.router
            .stage_generation(next_generation, partitioned.candidate_grants.clone());

        // Phase 3a: Load all candidate adapters before quiescing outgoing.
        let mut new_adapters: Vec<Box<dyn AdapterGeneration>> = Vec::new();
        let mut new_contributions = ExtensionContributionSet::new();
        let mut new_errors = partitioned.errors;
        for (runtime_kind, specs) in &partitioned.partitions {
            let adapter = &self.adapters[runtime_kind];
            let loaded = match adapter
                .load_generation_with_scope(
                    next_generation,
                    specs,
                    &host_caps,
                    self.router.clone(),
                    &scope,
                )
                .await
            {
                Ok(loaded) => loaded,
                Err(err) => {
                    for candidate in &new_adapters {
                        let _ = candidate.shutdown(self.shutdown_grace).await;
                    }
                    self.router.rollback_staged_generation();
                    self.router.leases().revoke_generation(next_generation);
                    return Err(err);
                }
            };
            new_contributions.merge(loaded.contributions().clone());
            new_errors.extend(loaded.load_errors().iter().cloned());
            new_adapters.push(loaded);
        }

        let candidate_preview = AdapterPreview {
            contributions: new_contributions.clone(),
            load_errors: new_errors.clone(),
        };
        if let Err(err) = self.reload_policy.validate_preview(&candidate_preview) {
            for candidate in &new_adapters {
                let _ = candidate.shutdown(self.shutdown_grace).await;
            }
            self.router.rollback_staged_generation();
            self.router.leases().revoke_generation(next_generation);
            return Err(err);
        }

        // Phase 2: Candidate load succeeded; quiesce outgoing generation.
        let cancelled_jobs = if outgoing.generation > 0 {
            self.quiesce_generation(&outgoing, &scope, SessionShutdownReason::Reload)
                .await
        } else {
            Vec::new()
        };
        if outgoing.generation > 0 {
            self.router.leases().revoke_generation(outgoing.generation);
        }

        // Phase 3b: Commit grants and snapshot, then dispatch session_start.

        let mut committed_grants = HashMap::new();
        let mut loaded_extension_ids = Vec::new();
        for entry in &new_contributions.entries {
            loaded_extension_ids.push(entry.extension_id.clone());
            if let Some(grants) = partitioned.candidate_grants.get(&entry.extension_id) {
                committed_grants.insert(entry.extension_id.clone(), grants.clone());
            } else {
                committed_grants.insert(entry.extension_id.clone(), BTreeSet::new());
            }
        }

        let extension_infos = build_extension_infos(
            &spec_by_id,
            &new_contributions,
            &committed_grants,
            &new_errors,
        );

        let new_active = Arc::new(ActiveGeneration {
            generation: next_generation,
            adapters: new_adapters,
            contributions: new_contributions,
            load_errors: new_errors.clone(),
            extension_infos,
        });

        // Commit both router grants and active snapshot before session_start so
        // handlers invoked during session_start see the new live generation.
        self.router
            .sync_generation(next_generation, committed_grants);
        *self.active.write().expect("composite active lock poisoned") = new_active.clone();

        for adapter in &new_active.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleEvent::SessionStart {
                        reason,
                        session_id: Some(scope.session_id.clone()),
                    },
                    scope.clone(),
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
            load_errors: new_errors,
        })
    }

    pub async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        for adapter in &current.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(event.clone(), scope.clone())
                .await
            {
                warn!(
                    generation = current.generation,
                    error = %err.message,
                    "adapter lifecycle dispatch failed"
                );
            }
        }
        Ok(())
    }

    pub async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        for adapter in &current.adapters {
            if let Err(err) = adapter.dispatch_bus(envelope.clone()).await {
                warn!(
                    generation = current.generation,
                    topic = %envelope.topic,
                    error = %err.message,
                    "adapter bus dispatch failed"
                );
            }
        }
        Ok(())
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
            self.quiesce_generation(&outgoing, &scope, SessionShutdownReason::Shutdown)
                .await;
            self.router.leases().revoke_generation(outgoing.generation);
        }
        let next_gen = outgoing.generation + 1;
        self.router.sync_generation(next_gen, HashMap::new());
        *self.active.write().expect("composite active lock poisoned") =
            Arc::new(ActiveGeneration::empty(next_gen));
        Ok(())
    }

    async fn quiesce_generation(
        &self,
        outgoing: &ActiveGeneration,
        scope: &AbiExecutionScope,
        reason: SessionShutdownReason,
    ) -> Vec<crate::services::JobRecord> {
        for adapter in &outgoing.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(LifecycleEvent::SessionShutdown { reason }, scope.clone())
                .await
            {
                warn!(
                    generation = outgoing.generation,
                    error = %err.message,
                    "adapter session_shutdown dispatch failed"
                );
            }
        }
        if let Some(bus) = &self.bus
            && let Err(err) = bus.drain(outgoing.generation, self.drain_timeout).await
        {
            warn!(
                generation = outgoing.generation,
                error = %err,
                "bus drain failed during generation quiesce"
            );
        }
        let cancelled_jobs = if let Some(jobs) = &self.jobs {
            jobs.cancel_generation_records(outgoing.generation).await
        } else {
            Vec::new()
        };
        if let Some(timer) = &self.timer {
            timer.cancel_generation(outgoing.generation);
        }
        if let Some(ui) = &self.ui {
            ui.clear_ephemeral_for_generation(outgoing.generation).await;
        }
        for adapter in &outgoing.adapters {
            if let Err(err) = adapter.shutdown(self.shutdown_grace).await {
                warn!(
                    generation = outgoing.generation,
                    error = %err.message,
                    "adapter shutdown failed"
                );
            }
        }
        cancelled_jobs
    }

    fn partition_and_validate(
        &self,
        discovered: Vec<ExtensionLoadSpec>,
        host_caps: &BTreeSet<String>,
    ) -> PartitionedSpecs {
        let mut partitions: BTreeMap<String, Vec<ExtensionLoadSpec>> = BTreeMap::new();
        let mut errors = Vec::new();
        let mut candidate_grants = HashMap::new();

        for spec in discovered {
            let Some(runtime_kind) = spec
                .manifest
                .runtime
                .as_deref()
                .or(self.default_runtime.as_deref())
                .map(ToOwned::to_owned)
            else {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    "unknown",
                    "extension manifest omits `runtime` and host defines no default runtime",
                ));
                continue;
            };
            if !self.adapters.contains_key(&runtime_kind) {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.clone(),
                    format!("no adapter registered for runtime `{runtime_kind}`"),
                ));
                continue;
            }
            if let Err(err) = spec.manifest.validate() {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind,
                    err.message,
                ));
                continue;
            }
            match self.compute_grants(&spec, &runtime_kind, host_caps) {
                Ok(grants) => {
                    candidate_grants.insert(spec.id.clone(), grants);
                    partitions.entry(runtime_kind).or_default().push(spec);
                }
                Err(error) => errors.push(error),
            }
        }

        PartitionedSpecs {
            partitions,
            errors,
            candidate_grants,
        }
    }

    fn compute_grants(
        &self,
        spec: &ExtensionLoadSpec,
        runtime_kind: &str,
        host_caps: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, ExtensionLoadError> {
        let mut grants = BTreeSet::new();
        for cap in &spec.manifest.requires {
            if !host_caps.contains(cap) {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.to_string(),
                    format!("missing requirement: {cap}"),
                ));
            }
            if let Some(consented) = &spec.consented_capabilities
                && !consented.contains(cap)
            {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.to_string(),
                    format!("required capability `{cap}` is not consented"),
                ));
            }
            grants.insert(cap.clone());
        }
        for cap in &spec.manifest.optional_requires {
            let host_allows = host_caps.contains(cap);
            let consent_allows = spec
                .consented_capabilities
                .as_ref()
                .is_none_or(|consented| consented.contains(cap));
            if host_allows && consent_allows {
                grants.insert(cap.clone());
            }
        }
        Ok(grants)
    }
}

fn spec_source(spec: &ExtensionLoadSpec) -> Option<String> {
    let root = spec.root_dir.as_ref()?;
    let path = match spec.manifest.entry.as_deref() {
        Some(entry) if !entry.trim().is_empty() => root.join(entry),
        _ => root.clone(),
    };
    Some(path.display().to_string())
}

fn build_extension_infos(
    spec_by_id: &HashMap<String, ExtensionLoadSpec>,
    contributions: &ExtensionContributionSet,
    committed_grants: &HashMap<String, BTreeSet<String>>,
    errors: &[ExtensionLoadError],
) -> Vec<ExtensionRuntimeInfo> {
    let mut infos: Vec<ExtensionRuntimeInfo> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for entry in &contributions.entries {
        let spec = spec_by_id.get(&entry.extension_id);
        let capabilities = committed_grants
            .get(&entry.extension_id)
            .map(|caps| caps.iter().cloned().collect())
            .unwrap_or_default();
        let info = ExtensionRuntimeInfo {
            id: entry.extension_id.clone(),
            name: spec
                .map(|s| s.manifest.name.clone())
                .unwrap_or_else(|| entry.extension_id.clone()),
            version: spec.map(|s| s.manifest.version.clone()).unwrap_or_default(),
            origin: entry.origin.clone(),
            source: spec.and_then(spec_source),
            api_version: spec.map(|s| s.manifest.api_version.to_string()),
            capabilities,
            errors: Vec::new(),
        };
        index_by_id.insert(entry.extension_id.clone(), infos.len());
        infos.push(info);
    }

    for err in errors {
        if let Some(&idx) = index_by_id.get(&err.extension_id) {
            infos[idx].errors.push(err.clone());
        } else {
            let spec = spec_by_id.get(&err.extension_id);
            let info = ExtensionRuntimeInfo {
                id: err.extension_id.clone(),
                name: spec
                    .map(|s| s.manifest.name.clone())
                    .unwrap_or_else(|| err.extension_id.clone()),
                version: spec.map(|s| s.manifest.version.clone()).unwrap_or_default(),
                origin: spec.map(|s| s.origin.clone()).unwrap_or_else(|| {
                    loom_ext::abi::ExtensionOrigin::extension(&err.extension_id)
                }),
                source: spec.and_then(spec_source),
                api_version: spec.map(|s| s.manifest.api_version.to_string()),
                capabilities: Vec::new(),
                errors: vec![err.clone()],
            };
            index_by_id.insert(err.extension_id.clone(), infos.len());
            infos.push(info);
        }
    }

    infos
}
