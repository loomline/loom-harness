//! Builder for [`CompositeExtensionHost`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use loom_core::LoomError;
use loom_ext::abi::{BusEnvelope, BusService, RuntimeAdapter, ServiceHandler};
use tokio::sync::Mutex;

use super::{
    ActiveGeneration, AllowAllReloadPolicy, CompositeExtensionHost, DEFAULT_DRAIN_TIMEOUT,
    DEFAULT_SHUTDOWN_GRACE, ReloadPolicy, dispatch_bus_to_generation,
};
use crate::participant::{BusDrainParticipant, GenerationParticipant};
use crate::router::ScopedServiceRouter;
use crate::services::admission::DefaultInputAdmissionService;
use crate::services::bus::LazyBusService;
use crate::services::jobs::ScopedJobService;
use crate::services::timer::LazyTimerService;
use crate::services::ui::ScopedUiService;

/// Builder for [`CompositeExtensionHost`].
pub struct CompositeHostBuilder {
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    default_runtime: Option<String>,
    host_capabilities: BTreeSet<String>,
    custom_points: BTreeMap<String, crate::custom_points::CompiledCustomPoint>,
    router: Arc<ScopedServiceRouter>,
    reload_policy: Arc<dyn ReloadPolicy>,
    bus: Option<Arc<dyn BusService>>,
    bus_participant: Option<Arc<dyn GenerationParticipant>>,
    lazy_bus: Option<Arc<LazyBusService>>,
    jobs: Option<Arc<ScopedJobService>>,
    timer: Option<Arc<LazyTimerService>>,
    ui: Option<Arc<ScopedUiService>>,
    admission: Option<Arc<DefaultInputAdmissionService>>,
    extra_participants: Vec<Arc<dyn GenerationParticipant>>,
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
            bus_participant: None,
            lazy_bus: None,
            jobs: None,
            timer: None,
            ui: None,
            admission: None,
            extra_participants: Vec::new(),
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

    /// Registers a custom [`GenerationParticipant`] to receive atomic reload,
    /// rollback, quiesce, commit, post-commit, and shutdown notifications.
    pub fn with_generation_participant(
        mut self,
        participant: Arc<dyn GenerationParticipant>,
    ) -> Self {
        self.extra_participants.push(participant);
        self
    }

    /// Convenience helper registering a service as both a router
    /// [`ServiceHandler`] and a [`GenerationParticipant`].
    pub fn with_participant_service<S>(self, service: Arc<S>) -> Self
    where
        S: ServiceHandler + GenerationParticipant + 'static,
    {
        self.router.register_service(service.clone());
        self.with_generation_participant(service)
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
        self.bus_participant = Some(bus.clone());
        self.lazy_bus = Some(bus);
        self
    }

    pub fn with_bus_service(mut self, bus: Arc<dyn BusService>) -> Self {
        self.bus_participant = Some(Arc::new(BusDrainParticipant(bus.clone())));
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

        // Canonical built-in quiesce order (bus -> jobs -> timer -> ui ->
        // admission) stays independent of builder call order; custom
        // participants follow in registration order.
        let mut participants: Vec<Arc<dyn GenerationParticipant>> = Vec::new();
        if let Some(bus_participant) = &self.bus_participant {
            participants.push(bus_participant.clone());
        }
        if let Some(jobs) = &self.jobs {
            participants.push(jobs.clone());
        }
        if let Some(timer) = &self.timer {
            participants.push(timer.clone());
        }
        if let Some(ui) = &self.ui {
            participants.push(ui.clone());
        }
        if let Some(admission) = &self.admission {
            participants.push(admission.clone());
        }
        participants.extend(self.extra_participants);

        self.router.set_require_call_leases(true);
        CompositeExtensionHost {
            adapters: self.adapters,
            default_runtime: self.default_runtime,
            host_capabilities: RwLock::new(self.host_capabilities),
            custom_points: RwLock::new(self.custom_points),
            router: self.router,
            reload_policy: self.reload_policy,
            participants,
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
