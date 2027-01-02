//! ABI host services and [`RuntimeExtensionController`] backed by `loom-ext-host`.

pub mod admission;
#[cfg(feature = "collab")]
pub mod artifacts;
#[cfg(feature = "collab")]
pub mod board;
pub mod jobs;
pub mod model_control;
pub mod nested_tool;
pub mod session_control;
pub mod session_log;
pub mod subagent;
#[cfg(feature = "tasks")]
pub mod tasks;
pub mod tool_control;
#[cfg(feature = "app-server")]
pub mod ui_bridge;

use std::path::PathBuf;
use std::sync::Arc;

use loom_core::NestedToolLimits;
use loom_ext::abi::{
    HostCapabilities, InputAdmissionPredicate, JOBS_CANCEL, JOBS_READ, JOBS_SUBMIT, MODEL_CALL,
    RuntimeAdapter, ServiceHandler, TURN_READ, UI_DESCRIPTOR, UiBrokerBackend,
};
use loom_ext_host::{
    CompositeExtensionHost, DefaultInputAdmissionService, ExtensionRuntimeSettings, FsCacheService,
    LazyBusService, LazyTimerService, MemoryCacheService, ReloadPolicy, ScopedJobService,
    ScopedUiService, TimerFiredSink,
};
use loom_session::SessionStore;

pub use admission::RuntimeInputAdmitter;
#[cfg(feature = "collab")]
pub use artifacts::RuntimeMilestoneArtifactsService;
#[cfg(feature = "collab")]
pub use board::RuntimeBoardService;
pub use jobs::{
    JOB_RECORD_KIND, ModelRuntimeContext, RuntimeJobExecutor, UsageObserver,
    build_model_complete_sink, recover_abandoned_jobs,
};
pub use model_control::{
    ModelControlRequest, ModelControlSnapshot, QueuedModelControlRequest,
    RuntimeModelControlService,
};
pub use nested_tool::RuntimeNestedToolService;
pub use session_control::{
    QueuedControlRequest, RuntimeSessionControlService, SessionHandoffCallback, scope_turn_callback,
};
pub use session_log::RuntimeSessionLogService;
pub use subagent::{RuntimeSubagentService, SubagentControlPort};
#[cfg(feature = "tasks")]
pub use tasks::RuntimeTasksService;
pub use tool_control::{
    RuntimeToolCatalogService, RuntimeToolControlService, SessionToolRegistry,
    TOOL_CONTROL_METADATA_KEY, TOOL_CONTROL_METADATA_NAMESPACE, ToolControlState,
    persist_tool_control, read_persisted_tool_control,
};
#[cfg(feature = "app-server")]
pub use ui_bridge::RuntimeUiBrokerBridge;

/// Returns standard host capabilities plus the operation tokens required by the
/// standard `loom-ext-host` services (`jobs:*`, `turn:read`, `ui:descriptor`).
pub fn default_host_capabilities() -> HostCapabilities {
    HostCapabilities::standard()
        .with_capability(JOBS_SUBMIT)
        .with_capability(JOBS_CANCEL)
        .with_capability(JOBS_READ)
        .with_capability(TURN_READ)
        .with_capability(UI_DESCRIPTOR)
}

/// High-level controller bundling a [`CompositeExtensionHost`] and all wired
/// ABI host services for one runtime host.
pub struct RuntimeExtensionController {
    pub host: Arc<CompositeExtensionHost>,
    pub admission: Arc<DefaultInputAdmissionService>,
    pub admitter: Arc<RuntimeInputAdmitter>,
    pub jobs: Arc<ScopedJobService>,
    pub job_executor: Arc<RuntimeJobExecutor>,
    pub ui: Arc<ScopedUiService>,
    pub session_log: Arc<RuntimeSessionLogService>,
    pub session_control: Arc<RuntimeSessionControlService>,
    pub model_control: Arc<RuntimeModelControlService>,
    pub nested_tool: Arc<RuntimeNestedToolService>,
    pub subagent: Arc<RuntimeSubagentService>,
    pub tool_registry: Arc<SessionToolRegistry>,
    pub timer: Arc<LazyTimerService>,
    #[cfg(feature = "collab")]
    pub board: Option<Arc<RuntimeBoardService>>,
    #[cfg(feature = "collab")]
    pub artifacts: Option<Arc<RuntimeMilestoneArtifactsService>>,
    #[cfg(feature = "tasks")]
    pub tasks: Option<Arc<RuntimeTasksService>>,
    pub bus: Arc<LazyBusService>,
    pub cache: Arc<dyn ServiceHandler>,
}

impl RuntimeExtensionController {
    pub fn builder(store: Arc<dyn SessionStore>) -> RuntimeExtensionControllerBuilder {
        RuntimeExtensionControllerBuilder::new(store)
    }

    pub fn host(&self) -> Arc<CompositeExtensionHost> {
        Arc::clone(&self.host)
    }

    /// Returns the controller's `RuntimeExtensionController` cache/log namespace
    /// and exposes `is_idle`.
    pub fn is_idle(&self, session_id: &str) -> bool {
        self.host.is_idle(session_id)
    }

    /// Cancels active jobs and clears per-session admission, control, state,
    /// and UI state for `session_id`.
    pub async fn clear_session(&self, session_id: &str) {
        self.jobs.cancel_session(session_id).await;
        self.admitter.clear_session(session_id);
        self.session_control.clear_active_cancel(session_id);
        self.session_control
            .clear_control_requests_for_session(session_id);
        self.model_control.clear_session(session_id);
        self.session_log.clear_state_updates_for_session(session_id);
        self.session_log
            .clear_content_updates_for_session(session_id);
        self.timer.cancel_session(session_id);
        self.nested_tool.unregister_agent(session_id);
        self.tool_registry.clear_session(session_id);
        self.ui.clear_session(session_id);
    }
}

/// Builder for [`RuntimeExtensionController`].
pub struct RuntimeExtensionControllerBuilder {
    store: Arc<dyn SessionStore>,
    adapters: Vec<Arc<dyn RuntimeAdapter>>,
    default_runtime: Option<String>,
    capabilities: HostCapabilities,
    settings: ExtensionRuntimeSettings,
    reload_policy: Option<Arc<dyn ReloadPolicy>>,
    predicates: Vec<Arc<dyn InputAdmissionPredicate>>,
    custom_services: Vec<Arc<dyn ServiceHandler>>,
    cache_root: Option<PathBuf>,
    job_log_namespace: Option<String>,
    ui_broker: Option<Arc<dyn UiBrokerBackend>>,
    model_context: Option<ModelRuntimeContext>,
    usage_observer: Option<UsageObserver>,
    nested_tool_limits: NestedToolLimits,
    subagent_port: Option<Arc<dyn SubagentControlPort>>,
    handoff_callback: Option<SessionHandoffCallback>,
    enable_tool_catalog: bool,
    enable_tool_control: bool,
    enable_model_control: bool,
    tool_catalog_override: Option<Arc<dyn ServiceHandler>>,
    tool_control_override: Option<Arc<dyn ServiceHandler>>,
    model_control_override: Option<Arc<dyn ServiceHandler>>,
    #[cfg(feature = "collab")]
    board: Option<Arc<loom_collab::SharedBoardService>>,
    #[cfg(feature = "collab")]
    milestones: Option<Arc<loom_collab::MilestoneArtifactStore>>,
    #[cfg(feature = "tasks")]
    task_registry: Option<Arc<loom_tasks::TaskRegistry>>,
}

impl RuntimeExtensionControllerBuilder {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store,
            adapters: Vec::new(),
            default_runtime: None,
            capabilities: default_host_capabilities(),
            settings: ExtensionRuntimeSettings::default(),
            reload_policy: None,
            predicates: Vec::new(),
            custom_services: Vec::new(),
            cache_root: None,
            job_log_namespace: None,
            ui_broker: None,
            model_context: None,
            usage_observer: None,
            nested_tool_limits: NestedToolLimits::default(),
            subagent_port: None,
            handoff_callback: None,
            enable_tool_catalog: true,
            enable_tool_control: true,
            enable_model_control: true,
            tool_catalog_override: None,
            tool_control_override: None,
            model_control_override: None,
            #[cfg(feature = "collab")]
            board: None,
            #[cfg(feature = "collab")]
            milestones: None,
            #[cfg(feature = "tasks")]
            task_registry: None,
        }
    }

    pub fn with_adapter(mut self, adapter: Arc<dyn RuntimeAdapter>) -> Self {
        self.adapters.push(adapter);
        self
    }

    pub fn with_default_runtime(mut self, runtime_kind: impl Into<String>) -> Self {
        self.default_runtime = Some(runtime_kind.into());
        self
    }

    pub fn with_capabilities(mut self, capabilities: HostCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_capability(mut self, capability: impl AsRef<str>) -> Self {
        self.capabilities = self.capabilities.with_capability(capability);
        self
    }

    pub fn with_settings(mut self, settings: ExtensionRuntimeSettings) -> Self {
        self.settings = settings;
        self
    }

    pub fn with_reload_policy(mut self, policy: Arc<dyn ReloadPolicy>) -> Self {
        self.reload_policy = Some(policy);
        self
    }

    pub fn with_admission_predicate(mut self, predicate: Arc<dyn InputAdmissionPredicate>) -> Self {
        self.predicates.push(predicate);
        self
    }

    pub fn with_service(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.custom_services.push(handler);
        self
    }

    /// Uses [`FsCacheService`] rooted at `root` when `Some`, or
    /// [`MemoryCacheService`] for workspace-less hosts when `None`.
    pub fn with_cache_root(mut self, root: Option<PathBuf>) -> Self {
        self.cache_root = root;
        self
    }

    pub fn with_job_log_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.job_log_namespace = Some(namespace.into());
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn UiBrokerBackend>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn with_model_context(mut self, context: Option<ModelRuntimeContext>) -> Self {
        self.model_context = context;
        self
    }

    pub fn with_usage_observer(mut self, observer: Option<UsageObserver>) -> Self {
        self.usage_observer = observer;
        self
    }

    pub fn with_nested_tool_limits(mut self, limits: NestedToolLimits) -> Self {
        self.nested_tool_limits = limits;
        self
    }

    pub fn with_subagent_port(mut self, port: Arc<dyn SubagentControlPort>) -> Self {
        self.subagent_port = Some(port);
        self
    }

    pub fn with_handoff_callback(mut self, callback: SessionHandoffCallback) -> Self {
        self.handoff_callback = Some(callback);
        self
    }

    pub fn without_tool_catalog(mut self) -> Self {
        self.enable_tool_catalog = false;
        self
    }

    pub fn without_tool_control(mut self) -> Self {
        self.enable_tool_control = false;
        self
    }

    pub fn with_tool_catalog_service(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.tool_catalog_override = Some(handler);
        self
    }

    pub fn with_tool_control_service(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.tool_control_override = Some(handler);
        self
    }

    pub fn without_model_control(mut self) -> Self {
        self.enable_model_control = false;
        self
    }

    pub fn with_model_control_service(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.model_control_override = Some(handler);
        self
    }

    #[cfg(feature = "collab")]
    pub fn with_board(mut self, board: Arc<loom_collab::SharedBoardService>) -> Self {
        self.board = Some(board);
        self
    }

    #[cfg(feature = "collab")]
    pub fn with_milestones(mut self, milestones: Arc<loom_collab::MilestoneArtifactStore>) -> Self {
        self.milestones = Some(milestones);
        self
    }

    #[cfg(feature = "tasks")]
    pub fn with_task_registry(mut self, registry: Arc<loom_tasks::TaskRegistry>) -> Self {
        self.task_registry = Some(registry);
        self
    }

    pub fn build(self) -> RuntimeExtensionController {
        let admission = Arc::new(DefaultInputAdmissionService::new());
        for predicate in self.predicates {
            admission.add_predicate(predicate);
        }
        let admitter = Arc::new(RuntimeInputAdmitter::new(
            Arc::clone(&self.store),
            self.settings.clone(),
            Arc::clone(&admission),
        ));
        admission.set_admitter(Arc::clone(&admitter) as Arc<dyn loom_ext_host::InputAdmitter>);

        let mut jobs =
            ScopedJobService::new().with_capabilities(MODEL_CALL, MODEL_CALL, MODEL_CALL);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            jobs = jobs.with_runtime_handle(handle);
        }
        if let Some(namespace) = self.job_log_namespace {
            jobs = jobs.with_log_namespace(namespace);
        }
        let jobs = Arc::new(jobs);
        let job_executor = Arc::new(RuntimeJobExecutor::with_log_namespace(
            Arc::clone(&self.store),
            self.settings.clone(),
            jobs.log_namespace(),
        ));
        job_executor.set_model_context(self.model_context);
        job_executor.set_usage_observer(self.usage_observer);
        jobs.set_executor(Arc::clone(&job_executor) as Arc<dyn loom_ext_host::JobExecutor>);

        let ui = Arc::new(ScopedUiService::new());
        if let Some(broker) = self.ui_broker {
            ui.set_broker(broker);
        }

        let session_log = Arc::new(RuntimeSessionLogService::new(Arc::clone(&self.store)));
        let session_control = Arc::new(RuntimeSessionControlService::new(Arc::clone(&admission)));
        if let Some(callback) = self.handoff_callback {
            session_control.set_handoff_callback(Some(callback));
        }
        let model_control = Arc::new(RuntimeModelControlService::with_store(Arc::clone(
            &self.store,
        )));
        let nested_tool = Arc::new(RuntimeNestedToolService::with_limits(
            self.nested_tool_limits,
        ));
        let subagent = Arc::new(RuntimeSubagentService::new());
        if let Some(port) = self.subagent_port {
            subagent.set_port(Some(port));
        }
        let tool_registry = Arc::new(SessionToolRegistry::with_store(Arc::clone(&self.store)));
        let mut timer = LazyTimerService::new();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            timer = timer.with_runtime_handle(handle);
        }
        let timer = Arc::new(timer);
        #[cfg(feature = "collab")]
        let board = self
            .board
            .map(|service| Arc::new(RuntimeBoardService::new(service)));
        #[cfg(feature = "collab")]
        let artifacts = self
            .milestones
            .map(|store| Arc::new(RuntimeMilestoneArtifactsService::new(store)));
        #[cfg(feature = "tasks")]
        let tasks = self
            .task_registry
            .map(|registry| Arc::new(RuntimeTasksService::new(registry)));
        let mut bus = LazyBusService::new();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            bus = bus.with_runtime_handle(handle);
        }
        let bus = Arc::new(bus);
        let cache: Arc<dyn ServiceHandler> = match self.cache_root {
            Some(root) => Arc::new(FsCacheService::new(root)),
            None => Arc::new(MemoryCacheService::new()),
        };

        let mut host_builder = CompositeExtensionHost::builder()
            .with_capabilities(self.capabilities.tokens().iter().map(str::to_string))
            .with_lazy_bus(Arc::clone(&bus))
            .with_jobs(Arc::clone(&jobs))
            .with_timer(Arc::clone(&timer))
            .with_ui(Arc::clone(&ui))
            .with_admission(Arc::clone(&admission))
            .with_service(Arc::clone(&session_log) as Arc<dyn ServiceHandler>)
            .with_service(Arc::clone(&session_control) as Arc<dyn ServiceHandler>)
            .with_service(Arc::clone(&nested_tool) as Arc<dyn ServiceHandler>)
            .with_service(Arc::clone(&subagent) as Arc<dyn ServiceHandler>)
            .with_service(Arc::clone(&cache));

        if self.enable_tool_catalog {
            let handler = self.tool_catalog_override.unwrap_or_else(|| {
                Arc::new(RuntimeToolCatalogService::new(Arc::clone(&tool_registry)))
            });
            host_builder = host_builder.with_service(handler);
        }
        if self.enable_tool_control {
            let handler = self.tool_control_override.unwrap_or_else(|| {
                Arc::new(RuntimeToolControlService::new(Arc::clone(&tool_registry)))
            });
            host_builder = host_builder.with_service(handler);
        }
        if self.enable_model_control {
            let handler = self
                .model_control_override
                .unwrap_or_else(|| Arc::clone(&model_control) as Arc<dyn ServiceHandler>);
            host_builder = host_builder.with_service(handler);
        }

        #[cfg(feature = "collab")]
        if let Some(board) = &board {
            host_builder = host_builder.with_service(Arc::clone(board) as Arc<dyn ServiceHandler>);
        }
        #[cfg(feature = "collab")]
        if let Some(artifacts) = &artifacts {
            host_builder =
                host_builder.with_service(Arc::clone(artifacts) as Arc<dyn ServiceHandler>);
        }
        #[cfg(feature = "tasks")]
        if let Some(tasks) = &tasks {
            host_builder = host_builder.with_service(Arc::clone(tasks) as Arc<dyn ServiceHandler>);
        }

        if let Some(default_runtime) = self.default_runtime {
            host_builder = host_builder.with_default_runtime(default_runtime);
        }
        if let Some(policy) = self.reload_policy {
            host_builder = host_builder.with_reload_policy(policy);
        }
        for adapter in self.adapters {
            host_builder = host_builder.with_adapter(adapter);
        }
        for service in self.custom_services {
            host_builder = host_builder.with_service(service);
        }

        let host = Arc::new(host_builder.build());
        admitter.set_host(Arc::downgrade(&host));
        jobs.set_completion_sink(build_model_complete_sink(Arc::downgrade(&host)));
        timer.set_sink(Some(build_timer_fired_sink(Arc::downgrade(&host))));

        RuntimeExtensionController {
            host,
            admission,
            admitter,
            jobs,
            job_executor,
            ui,
            session_log,
            session_control,
            model_control,
            nested_tool,
            subagent,
            tool_registry,
            timer,
            #[cfg(feature = "collab")]
            board,
            #[cfg(feature = "collab")]
            artifacts,
            #[cfg(feature = "tasks")]
            tasks,
            bus,
            cache,
        }
    }
}

fn build_timer_fired_sink(host: std::sync::Weak<CompositeExtensionHost>) -> TimerFiredSink {
    Arc::new(move |event, scope| {
        let host = host.clone();
        Box::pin(async move {
            let Some(host) = host.upgrade() else {
                return;
            };
            let _ = host.dispatch_lifecycle(event, scope).await;
        })
    })
}
