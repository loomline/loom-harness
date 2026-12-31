//! Multi-runtime extension host with 3-phase atomic load/reload.
//!
//! Composes multiple [`RuntimeAdapter`] implementations (native Rust, scripting
//! VMs, out-of-process RPC, or custom runtimes) under a single monotonic
//! generation clock and a single [`ScopedServiceRouter`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AdapterGeneration, AdapterPreview, BusDispatchRequest,
    BusEnvelope, BusService, CallLease, CallLeaseClaims, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, ExtensionRuntimeInfo, LifecycleDispatchRequest,
    LifecycleEvent, RuntimeAdapter, ScopedContributionsRequest, ServiceCall, ServiceError,
    ServiceHandler, SessionMutation, SessionShutdownReason, SessionStartReason,
    check_session_mutation,
};
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::warn;

use crate::reload::GrantedCapabilities;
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

/// Scoped contributions paired with RAII guards that revoke the call leases
/// bound to them when dropped.
pub struct ScopedContributions {
    contributions: ExtensionContributionSet,
    _guards: Vec<crate::lease::CallLeaseGuard>,
}

impl ScopedContributions {
    pub fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }
}

fn build_scoped_contributions(
    current: &ActiveGeneration,
    scope: AbiExecutionScope,
    leases: &BTreeMap<String, CallLease>,
) -> ExtensionContributionSet {
    let mut combined = ExtensionContributionSet::new();
    for adapter in &current.adapters {
        combined.merge(adapter.scoped_contributions(
            ScopedContributionsRequest::new(scope.clone()).with_leases(leases.clone()),
        ));
    }
    crate::reload::filter_accepted_contributions(
        &mut combined,
        &current.effective_grants,
        &current.rejected_extension_ids,
    );
    for entry in &mut combined.entries {
        crate::hook_guard::wrap_contribution_hooks(entry);
    }
    combined
}

fn mint_guarded_leases_with_router<'a>(
    router: &Arc<ScopedServiceRouter>,
    generation: u64,
    extension_ids: impl IntoIterator<Item = &'a String>,
    scope: &AbiExecutionScope,
    operation: &str,
) -> (
    Vec<crate::lease::CallLeaseGuard>,
    BTreeMap<String, CallLease>,
) {
    let mut guards = Vec::new();
    let mut leases = BTreeMap::new();
    for ext_id in extension_ids {
        let claims = CallLeaseClaims {
            extension_id: ext_id.clone(),
            generation,
            session_id: scope.session_id.clone(),
            invocation_id: format!("{operation}:{generation}:{ext_id}"),
            operation_id: Some(operation.to_string()),
            scope: scope.clone(),
        };
        let guard = router
            .leases()
            .mint_guarded(claims, None, CancellationToken::new());
        leases.insert(ext_id.clone(), guard.lease().clone());
        guards.push(guard);
    }
    (guards, leases)
}

async fn dispatch_bus_to_generation(
    current: &ActiveGeneration,
    router: &Arc<ScopedServiceRouter>,
    envelope: BusEnvelope,
) {
    let (_guards, leases) = mint_guarded_leases_with_router(
        router,
        current.generation,
        current.effective_grants.keys(),
        &envelope.scope,
        "bus",
    );
    for adapter in &current.adapters {
        if let Err(err) = adapter
            .dispatch_bus(BusDispatchRequest::new(envelope.clone()).with_leases(leases.clone()))
            .await
        {
            warn!(
                generation = current.generation,
                topic = %envelope.topic,
                error = %err.message,
                "adapter bus dispatch failed"
            );
        }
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
    pub(crate) extension_leases: BTreeMap<String, CallLease>,
    pub(crate) fired_once_custom_points: Arc<std::sync::Mutex<BTreeSet<(String, String, usize)>>>,
    pub(crate) rpc_seq: AtomicU64,
}

pub(crate) struct PartitionedSpecs {
    pub(crate) partitions: BTreeMap<String, Vec<ExtensionLoadSpec>>,
    pub(crate) errors: Vec<ExtensionLoadError>,
    pub(crate) candidate_grants: HashMap<String, BTreeSet<String>>,
}

impl ActiveGeneration {
    fn empty(generation: u64) -> Self {
        Self {
            generation,
            adapters: Vec::new(),
            contributions: ExtensionContributionSet::new(),
            effective_grants: BTreeMap::new(),
            rejected_extension_ids: BTreeSet::new(),
            load_errors: Vec::new(),
            extension_infos: Vec::new(),
            extension_leases: BTreeMap::new(),
            fired_once_custom_points: Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            rpc_seq: AtomicU64::new(1),
        }
    }
}

/// Builder for [`CompositeExtensionHost`].
pub struct CompositeHostBuilder {
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    default_runtime: Option<String>,
    host_capabilities: BTreeSet<String>,
    custom_points: BTreeMap<String, crate::custom_points::CompiledCustomPoint>,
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
            custom_points: BTreeMap::new(),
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

    /// Registers a host-owned custom gate, transform, or notify point.
    ///
    /// Rejects invalid descriptors or collisions with closed
    /// [`loom_core::HookPoint`] / built-in lifecycle event names.
    pub fn with_custom_point(
        mut self,
        descriptor: loom_ext::abi::CustomPointDescriptor,
    ) -> Result<Self, LoomError> {
        let compiled = crate::custom_points::CompiledCustomPoint::compile(descriptor)?;
        self.custom_points
            .insert(compiled.descriptor.point.clone(), compiled);
        Ok(self)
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
            let bus_router = Arc::clone(&self.router);
            lazy_bus.set_dispatcher(Arc::new(move |envelope: BusEnvelope| {
                let weak_active = weak_active.clone();
                let bus_router = Arc::clone(&bus_router);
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
                    dispatch_bus_to_generation(&current, &bus_router, envelope).await;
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
        self.router.set_require_call_leases(true);
        CompositeExtensionHost {
            adapters: self.adapters,
            default_runtime: self.default_runtime,
            host_capabilities: RwLock::new(self.host_capabilities),
            custom_points: RwLock::new(self.custom_points),
            router: self.router,
            reload_policy: self.reload_policy,
            bus: self.bus,
            jobs: self.jobs,
            timer: self.timer,
            ui: self.ui,
            admission: self.admission,
            drain_timeout: self.drain_timeout,
            shutdown_grace: self.shutdown_grace,
            reload_lock: Arc::new(Mutex::new(())),
            next_generation: AtomicU64::new(1),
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
    pub(crate) adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    pub(crate) default_runtime: Option<String>,
    pub(crate) host_capabilities: RwLock<BTreeSet<String>>,
    pub(crate) custom_points: RwLock<BTreeMap<String, crate::custom_points::CompiledCustomPoint>>,
    pub(crate) router: Arc<ScopedServiceRouter>,
    pub(crate) reload_policy: Arc<dyn ReloadPolicy>,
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

    pub fn contributions(&self) -> ExtensionContributionSet {
        self.active
            .read()
            .expect("composite active lock poisoned")
            .contributions
            .clone()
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

    pub fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let leases = if current.generation > 0 {
            self.mint_generation_leases(
                current.generation,
                current.effective_grants.keys(),
                &scope,
                "scoped_contributions",
            )
        } else {
            BTreeMap::new()
        };
        build_scoped_contributions(&current, scope, &leases)
    }

    /// Like [`Self::scoped_contributions`], but binds short-lived call leases
    /// revoked automatically when the returned [`ScopedContributions`] drops.
    pub fn scoped_contributions_guarded(&self, scope: AbiExecutionScope) -> ScopedContributions {
        let current = self
            .active
            .read()
            .expect("composite active lock poisoned")
            .clone();
        let (guards, leases) = if current.generation > 0 {
            mint_guarded_leases_with_router(
                &self.router,
                current.generation,
                current.effective_grants.keys(),
                &scope,
                "scoped_contributions",
            )
        } else {
            (Vec::new(), BTreeMap::new())
        };
        let contributions = build_scoped_contributions(&current, scope, &leases);
        ScopedContributions {
            contributions,
            _guards: guards,
        }
    }

    pub(crate) fn mint_generation_leases<'a>(
        &self,
        generation: u64,
        extension_ids: impl IntoIterator<Item = &'a String>,
        scope: &AbiExecutionScope,
        operation: &str,
    ) -> BTreeMap<String, CallLease> {
        let mut leases = BTreeMap::new();
        for ext_id in extension_ids {
            let claims = CallLeaseClaims {
                extension_id: ext_id.clone(),
                generation,
                session_id: scope.session_id.clone(),
                invocation_id: format!("{operation}:{generation}:{ext_id}"),
                operation_id: Some(operation.to_string()),
                scope: scope.clone(),
            };
            let lease = self
                .router
                .leases()
                .mint(claims, None, CancellationToken::new());
            leases.insert(ext_id.clone(), lease);
        }
        leases
    }

    pub(crate) fn mint_guarded_leases<'a>(
        &self,
        generation: u64,
        extension_ids: impl IntoIterator<Item = &'a String>,
        scope: &AbiExecutionScope,
        operation: &str,
    ) -> (
        Vec<crate::lease::CallLeaseGuard>,
        BTreeMap<String, CallLease>,
    ) {
        mint_guarded_leases_with_router(&self.router, generation, extension_ids, scope, operation)
    }

    /// Dispatches a namespaced extension RPC method (`ext/<id>/<method>`) atomically:
    /// reads `(generation, contribution, effective_grants)` under a single read lock,
    /// enforces `required_capability`, and mints a short-lived [`CallLease`] bound to
    /// `(extension_id, generation, scope)` for nested host service callbacks.
    pub async fn invoke_extension_rpc(
        &self,
        method: &str,
        params: Value,
        scope: AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, ServiceError> {
        let (generation, rpc, invocation_id) = {
            let current = self.active.read().expect("composite active lock poisoned");
            let rpc = current
                .contributions
                .rpc_methods()
                .find(|entry| entry.qualified_name() == method)
                .ok_or_else(|| {
                    ServiceError::NotFound(format!("unknown extension rpc method `{method}`"))
                })?;
            if let Some(required) = &rpc.required_capability {
                let allowed = current
                    .effective_grants
                    .get(&rpc.extension_id)
                    .is_some_and(|grants| grants.contains(required));
                if !allowed {
                    return Err(ServiceError::CapabilityDenied {
                        capability: required.clone(),
                    });
                }
            }
            let seq = current.rpc_seq.fetch_add(1, Ordering::Relaxed);
            (current.generation, rpc.clone(), format!("rpc:{seq}"))
        };
        if let Some(required) = &rpc.required_capability {
            self.router.check_scope_policy(&scope, required)?;
        }
        let claims = CallLeaseClaims {
            extension_id: rpc.extension_id.clone(),
            generation,
            session_id: scope.session_id.clone(),
            invocation_id,
            operation_id: Some(method.to_string()),
            scope: scope.clone(),
        };
        let lease_guard = self
            .router
            .leases()
            .mint_guarded(claims, None, cancel.clone());
        let call = ServiceCall {
            extension_id: rpc.extension_id.clone(),
            generation,
            scope,
            cancel,
            service: rpc.handler.service_name().to_string(),
            method: rpc.method.clone(),
            params,
            lease: Some(lease_guard.lease().clone()),
        };
        rpc.handler.invoke(call).await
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
    /// 2. Quiesce Outgoing (`session_shutdown`, `bus.drain`, cancel jobs, clear ephemeral UI, shutdown)
    /// 3. Commit & Activate (commit generation `N+1` + router grants BEFORE `session_start`)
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
        // `ExtensionInputResult` is enqueued asynchronously onto scripting VM
        // mailboxes and may execute after `dispatch_lifecycle` returns, so use
        // the generation-scoped lease (still revoked on reload/shutdown).
        let (_guards, leases) = if matches!(event, LifecycleEvent::ExtensionInputResult { .. }) {
            (Vec::new(), current.extension_leases.clone())
        } else {
            self.mint_guarded_leases(
                current.generation,
                current.effective_grants.keys(),
                &scope,
                "lifecycle",
            )
        };
        for adapter in &current.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleDispatchRequest::new(event.clone(), scope.clone())
                        .with_leases(leases.clone()),
                )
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
        dispatch_bus_to_generation(&current, &self.router, envelope).await;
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
        let next_gen = self.allocate_generation();
        let ui_plan = self
            .ui
            .as_ref()
            .map(|ui| ui.commit_generation_store(next_gen));
        if let Some(admission) = &self.admission {
            admission.clear_extension_predicates();
        }
        self.router.sync_generation(next_gen, HashMap::new());
        *self.active.write().expect("composite active lock poisoned") =
            Arc::new(ActiveGeneration::empty(next_gen));
        if let (Some(ui), Some(plan)) = (&self.ui, ui_plan) {
            ui.apply_broker_plan(plan).await;
        }
        Ok(())
    }

    pub(crate) async fn quiesce_generation(
        &self,
        outgoing: &ActiveGeneration,
        scope: &AbiExecutionScope,
        reason: SessionShutdownReason,
    ) -> Vec<crate::services::JobRecord> {
        let (_guards, leases) = self.mint_guarded_leases(
            outgoing.generation,
            outgoing.effective_grants.keys(),
            scope,
            "shutdown",
        );
        for adapter in &outgoing.adapters {
            if let Err(err) = adapter
                .dispatch_lifecycle(
                    LifecycleDispatchRequest::new(
                        LifecycleEvent::SessionShutdown { reason },
                        scope.clone(),
                    )
                    .with_leases(leases.clone()),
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

    pub(crate) fn partition_and_validate(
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
            if let Err(err) = spec.manifest.check_api_version(ABI_API_VERSION) {
                errors.push(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind,
                    err.message,
                ));
                continue;
            }
            let support_matrix = self.adapters[&runtime_kind].support_matrix();
            match self.compute_grants(&spec, &runtime_kind, host_caps, &support_matrix) {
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
        support_matrix: &loom_ext::abi::RuntimeSupportMatrix,
    ) -> Result<BTreeSet<String>, ExtensionLoadError> {
        let mut grants = BTreeSet::new();
        for cap in &spec.manifest.requires {
            if let Err(reason) = support_matrix.check_capability(cap) {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    runtime_kind.to_string(),
                    reason,
                ));
            }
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
            let runtime_allows = support_matrix.check_capability(cap).is_ok();
            let host_allows = host_caps.contains(cap);
            let consent_allows = spec
                .consented_capabilities
                .as_ref()
                .is_none_or(|consented| consented.contains(cap));
            if runtime_allows && host_allows && consent_allows {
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

pub(crate) fn build_extension_infos(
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
