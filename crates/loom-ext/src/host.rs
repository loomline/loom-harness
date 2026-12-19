//! Generation host, extension builder, and event dispatch helpers.
//!
//! [`ExtensionHost`] swaps complete [`ExtensionSnapshot`] generations
//! atomically. A new generation is assembled by an [`ExtensionBuilder`]
//! obtained from [`ExtensionHost::begin_generation`]; the previous snapshot
//! remains readable by in-flight callers until [`ExtensionHost::publish`]
//! swaps it in. Contexts and registration handles from older generations fail
//! writes with `stale extension generation`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use loom_core::{ErrorKind, LoomError};
use serde_json::Value;

use crate::api::{Extension, ExtensionApi, ExtensionId};
use crate::bus::BusSink;
use crate::cache::{CacheSink, EphemeralStore};
use crate::capability::{CapabilityGrant, HostCapabilities};
use crate::context::{EntrySink, ExtensionContext, GenerationClock};
use crate::event::{ExtensionEvent, Generation, SessionShutdownReason, SessionStartReason};
use crate::lifecycle::SessionControlSink;
use crate::manifest::{EXTENSION_API_VERSION, ExtensionManifest};
use crate::nested_tool::NestedToolExecutor;
use crate::registry::{ExtensionError, ExtensionInfo, ExtensionRegistry, ExtensionSnapshot};
use crate::runtime::{ExecutionScope, ModelJobSink, RuntimeInputSink};
use crate::ui::ExtensionUiBroker;
use crate::ui_descriptors::UiDescriptorSink;

/// Owns the current published [`ExtensionSnapshot`] and its generation clock.
/// Pure in-memory state; loading files and scripting runtimes belong to the
/// host application and the Lua bridge.
pub struct ExtensionHost {
    clock: Arc<GenerationClock>,
    snapshot: RwLock<Arc<ExtensionSnapshot>>,
    host_capabilities: RwLock<HostCapabilities>,
    entry_sink: Option<Arc<dyn EntrySink>>,
    ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    ui_descriptor_sink: Option<Arc<dyn UiDescriptorSink>>,
    input_sink: Option<Arc<dyn RuntimeInputSink>>,
    model_job_sink: Option<Arc<dyn ModelJobSink>>,
    session_control_sink: Option<Arc<dyn SessionControlSink>>,
    bus_sink: Option<Arc<dyn BusSink>>,
    cache_sink: Option<Arc<dyn CacheSink>>,
    nested_tool_executor: Option<Arc<dyn NestedToolExecutor>>,
    ephemeral_store: EphemeralStore,
    extension_configs: BTreeMap<String, Value>,
}

/// Alternative name for [`ExtensionHost`] emphasizing generation ownership.
pub type GenerationHost = ExtensionHost;

impl Default for ExtensionHost {
    fn default() -> Self {
        Self::new(HostCapabilities::default())
    }
}

impl ExtensionHost {
    pub fn new(host_capabilities: HostCapabilities) -> Self {
        Self {
            clock: Arc::new(GenerationClock::new(Generation::ZERO)),
            snapshot: RwLock::new(Arc::new(ExtensionSnapshot::empty(Generation::ZERO))),
            host_capabilities: RwLock::new(host_capabilities),
            entry_sink: None,
            ui_broker: None,
            ui_descriptor_sink: None,
            input_sink: None,
            model_job_sink: None,
            session_control_sink: None,
            bus_sink: None,
            cache_sink: None,
            nested_tool_executor: None,
            ephemeral_store: Arc::new(Mutex::new(HashMap::new())),
            extension_configs: BTreeMap::new(),
        }
    }

    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtensionUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn with_ui_descriptor_sink(mut self, sink: Arc<dyn UiDescriptorSink>) -> Self {
        self.ui_descriptor_sink = Some(sink);
        self
    }

    pub fn with_input_sink(mut self, sink: Arc<dyn RuntimeInputSink>) -> Self {
        self.input_sink = Some(sink);
        self
    }

    pub fn with_model_job_sink(mut self, sink: Arc<dyn ModelJobSink>) -> Self {
        self.model_job_sink = Some(sink);
        self
    }

    pub fn with_session_control_sink(mut self, sink: Arc<dyn SessionControlSink>) -> Self {
        self.session_control_sink = Some(sink);
        self
    }

    pub fn with_bus_sink(mut self, sink: Arc<dyn BusSink>) -> Self {
        self.bus_sink = Some(sink);
        self
    }

    pub fn with_cache_sink(mut self, sink: Arc<dyn CacheSink>) -> Self {
        self.cache_sink = Some(sink);
        self
    }

    pub fn with_nested_tool_executor(mut self, executor: Arc<dyn NestedToolExecutor>) -> Self {
        self.nested_tool_executor = Some(executor);
        self
    }

    /// Merged non-`enabled` extension configs keyed by manifest name (or
    /// extension id as a fallback). Attached to each extension context.
    pub fn with_extension_configs(mut self, configs: BTreeMap<String, Value>) -> Self {
        self.extension_configs = configs;
        self
    }

    /// Capabilities currently used to validate extensions added to future
    /// generations.
    pub fn host_capabilities(&self) -> HostCapabilities {
        self.host_capabilities
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Replaces the capabilities used to validate extensions added to future
    /// generations. Existing generations keep the grants they were built with.
    pub fn set_host_capabilities(&self, capabilities: HostCapabilities) {
        *self
            .host_capabilities
            .write()
            .unwrap_or_else(|error| error.into_inner()) = capabilities;
    }

    pub fn entry_sink(&self) -> Option<Arc<dyn EntrySink>> {
        self.entry_sink.clone()
    }

    pub fn ui_broker(&self) -> Option<Arc<dyn ExtensionUiBroker>> {
        self.ui_broker.clone()
    }

    pub fn ui_descriptor_sink(&self) -> Option<Arc<dyn UiDescriptorSink>> {
        self.ui_descriptor_sink.clone()
    }

    pub fn input_sink(&self) -> Option<Arc<dyn RuntimeInputSink>> {
        self.input_sink.clone()
    }

    pub fn model_job_sink(&self) -> Option<Arc<dyn ModelJobSink>> {
        self.model_job_sink.clone()
    }

    pub fn session_control_sink(&self) -> Option<Arc<dyn SessionControlSink>> {
        self.session_control_sink.clone()
    }

    pub fn bus_sink(&self) -> Option<Arc<dyn BusSink>> {
        self.bus_sink.clone()
    }

    pub fn cache_sink(&self) -> Option<Arc<dyn CacheSink>> {
        self.cache_sink.clone()
    }

    pub fn nested_tool_executor(&self) -> Option<Arc<dyn NestedToolExecutor>> {
        self.nested_tool_executor.clone()
    }

    /// Shared generation-scoped ephemeral store attached to every context.
    pub fn ephemeral_store(&self) -> EphemeralStore {
        Arc::clone(&self.ephemeral_store)
    }

    pub fn extension_configs(&self) -> BTreeMap<String, Value> {
        self.extension_configs.clone()
    }

    /// Currently published snapshot. Clones the `Arc`; old snapshots remain
    /// valid after later publishes.
    pub fn current(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Published snapshot generation.
    pub fn generation(&self) -> Generation {
        self.current().generation()
    }

    /// True when `generation` is the active generation whose handles and
    /// contexts may write. During an in-progress build the new generation is
    /// active before publication; abandoning the build restores the previous
    /// active generation.
    pub fn is_current(&self, generation: Generation) -> bool {
        self.clock.is_active(generation)
    }

    /// Starts building the next generation. Dropping the builder without
    /// finishing or publishing restores the previous active generation.
    pub fn begin_generation(&self) -> ExtensionBuilder<'_> {
        let generation = self.clock.begin_generation();
        self.ephemeral_store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|(entry_generation, _, _), _| *entry_generation >= generation.get());
        ExtensionBuilder {
            host: self,
            generation,
            registry: Some(ExtensionRegistry::new(Arc::clone(&self.clock))),
            scope: None,
            handed_off: false,
        }
    }

    /// Atomically publishes a finished snapshot. The snapshot generation must
    /// be the active generation and newer than the published one.
    pub fn publish(
        &self,
        snapshot: ExtensionSnapshot,
    ) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        let generation = snapshot.generation();
        let snapshot = Arc::new(snapshot);
        let mut current = self
            .snapshot
            .write()
            .unwrap_or_else(|error| error.into_inner());
        self.clock.confirm_publish(generation)?;
        *current = Arc::clone(&snapshot);
        Ok(snapshot)
    }
}

impl fmt::Debug for ExtensionHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionHost")
            .field("generation", &self.generation())
            .field("host_capabilities", &self.host_capabilities())
            .field("has_entry_sink", &self.entry_sink.is_some())
            .field("has_ui_broker", &self.ui_broker.is_some())
            .field("has_ui_descriptor_sink", &self.ui_descriptor_sink.is_some())
            .field("has_input_sink", &self.input_sink.is_some())
            .field("has_model_job_sink", &self.model_job_sink.is_some())
            .field(
                "has_session_control_sink",
                &self.session_control_sink.is_some(),
            )
            .field("has_bus_sink", &self.bus_sink.is_some())
            .field("has_cache_sink", &self.cache_sink.is_some())
            .field(
                "has_nested_tool_executor",
                &self.nested_tool_executor.is_some(),
            )
            .field("extension_configs", &self.extension_configs.len())
            .finish()
    }
}

/// Assembles the registrations of one generation before publication.
pub struct ExtensionBuilder<'a> {
    host: &'a ExtensionHost,
    generation: Generation,
    registry: Option<ExtensionRegistry>,
    scope: Option<ExecutionScope>,
    handed_off: bool,
}

impl<'a> ExtensionBuilder<'a> {
    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn host_capabilities(&self) -> HostCapabilities {
        self.host.host_capabilities()
    }

    /// Sets the execution scope attached to contexts built in this generation.
    pub fn set_scope(&mut self, scope: Option<ExecutionScope>) {
        self.scope = scope;
    }

    fn registry_ref(&self) -> &ExtensionRegistry {
        self.registry
            .as_ref()
            .expect("extension builder already finished")
    }

    fn registry_mut(&mut self) -> &mut ExtensionRegistry {
        self.registry
            .as_mut()
            .expect("extension builder already finished")
    }

    fn validate_new_extension(
        &self,
        id: &ExtensionId,
        manifest: &ExtensionManifest,
    ) -> Result<(), LoomError> {
        if id.as_str().trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "extension id must not be empty",
            ));
        }
        if self.registry_ref().has_extension(id) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("duplicate extension id `{id}`"),
            ));
        }
        manifest.validate()?;
        manifest.check_api_version(EXTENSION_API_VERSION)?;
        Ok(())
    }

    fn prepare_context(
        &self,
        id: &ExtensionId,
        manifest: &ExtensionManifest,
    ) -> Result<(ExtensionContext, ExtensionInfo), LoomError> {
        let capabilities = self.host.host_capabilities();
        let grant = CapabilityGrant::from_manifest(manifest, &capabilities)?;
        let context = ExtensionContext::new(
            id.clone(),
            self.generation,
            grant,
            Arc::clone(&self.host.clock),
        );
        let context = match &self.host.entry_sink {
            Some(sink) => context.with_entry_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.ui_broker {
            Some(broker) => context.with_ui_broker(Arc::clone(broker)),
            None => context,
        };
        let context = match &self.host.ui_descriptor_sink {
            Some(sink) => context.with_ui_descriptor_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.input_sink {
            Some(sink) => context.with_input_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.model_job_sink {
            Some(sink) => context.with_model_job_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.session_control_sink {
            Some(sink) => context.with_session_control_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.bus_sink {
            Some(sink) => context.with_bus_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.cache_sink {
            Some(sink) => context.with_cache_sink(Arc::clone(sink)),
            None => context,
        };
        let context = match &self.host.nested_tool_executor {
            Some(executor) => context.with_nested_tool_executor(Arc::clone(executor)),
            None => context,
        };
        let context = context.with_ephemeral_store(Arc::clone(&self.host.ephemeral_store));
        let config = self
            .host
            .extension_configs
            .get(&manifest.name)
            .or_else(|| self.host.extension_configs.get(id.as_str()));
        let context = match config {
            Some(config) => context.with_config(config.clone()),
            None => context,
        };
        let context = match &self.scope {
            Some(scope) => context.with_scope(scope.clone()),
            None => context,
        };
        let info = ExtensionInfo {
            id: id.clone(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            generation: self.generation,
        };
        Ok((context, info))
    }

    /// Validates the extension, derives its capability grant, runs
    /// `setup(&mut api)`, and commits its registrations. On failure all
    /// registrations made during setup are rolled back and the extension is
    /// not added.
    pub async fn add_extension(
        &mut self,
        id: impl Into<ExtensionId>,
        manifest: ExtensionManifest,
        mut extension: impl Extension + 'static,
    ) -> Result<(), LoomError> {
        let id = id.into();
        self.validate_new_extension(&id, &manifest)?;
        let (context, info) = self.prepare_context(&id, &manifest)?;
        let backup = self.registry_ref().backup_registrations();
        let result = {
            let registry = self.registry_mut();
            let mut api = ExtensionApi::new(registry, context.clone());
            extension.setup(&mut api).await
        };
        if let Err(error) = result {
            self.registry_mut().restore_registrations(backup);
            return Err(error);
        }
        self.registry_mut()
            .add_extension_record(info, context, Some(Box::new(extension)));
        Ok(())
    }

    /// Like [`Self::add_extension`], but records validation or setup failures
    /// as a contained [`ExtensionError`] and returns `false` instead of
    /// failing the build.
    pub async fn add_extension_contained(
        &mut self,
        id: impl Into<ExtensionId>,
        manifest: ExtensionManifest,
        extension: impl Extension + 'static,
    ) -> bool {
        let id = id.into();
        match self.add_extension(id.clone(), manifest, extension).await {
            Ok(()) => true,
            Err(error) => {
                self.record_error(ExtensionError::for_extension(id, error.to_string()));
                false
            }
        }
    }

    /// Low-level path: validates the extension and returns a capability-checked
    /// API for direct registrations without an [`Extension`] trait object.
    /// Registrations are committed as they are made.
    pub fn begin_extension(
        &mut self,
        id: impl Into<ExtensionId>,
        manifest: ExtensionManifest,
    ) -> Result<ExtensionApi<'_>, LoomError> {
        let id = id.into();
        self.validate_new_extension(&id, &manifest)?;
        let (context, info) = self.prepare_context(&id, &manifest)?;
        self.registry_mut()
            .add_extension_record(info, context.clone(), None);
        let registry = self.registry_mut();
        Ok(ExtensionApi::new(registry, context))
    }

    pub fn unregister(&mut self, handle: crate::api::RegistrationHandle) -> Result<(), LoomError> {
        self.registry_mut().unregister(handle)
    }

    pub fn record_error(&mut self, error: ExtensionError) {
        self.registry_mut().record_error(error);
    }

    /// Finishes the generation. The caller normally passes the result to
    /// [`ExtensionHost::publish`].
    pub fn finish(mut self) -> ExtensionSnapshot {
        self.handed_off = true;
        let registry = self
            .registry
            .take()
            .expect("extension builder finished twice");
        registry.into_snapshot(self.generation)
    }

    /// Alias for [`Self::finish`].
    pub fn build(self) -> ExtensionSnapshot {
        self.finish()
    }

    /// Finishes and atomically publishes in one step.
    pub fn publish(self) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        let host = self.host;
        let snapshot = self.finish();
        host.publish(snapshot)
    }
}

impl Drop for ExtensionBuilder<'_> {
    fn drop(&mut self) {
        if !self.handed_off {
            self.host.clock.abandon_generation(self.generation);
        }
    }
}

impl fmt::Debug for ExtensionBuilder<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionBuilder")
            .field("generation", &self.generation)
            .field("handed_off", &self.handed_off)
            .finish()
    }
}

/// Strict dispatch: calls matching handlers in registration order and stops
/// at the first error.
pub async fn dispatch_event(
    snapshot: &ExtensionSnapshot,
    event: &ExtensionEvent,
) -> Result<(), LoomError> {
    for entry in snapshot.handlers_matching(event.kind()) {
        entry.handler.handle(event, &entry.context).await?;
    }
    Ok(())
}

/// Notification dispatch: calls matching handlers in registration order,
/// logging and swallowing errors so every handler runs. Always returns `Ok`.
pub async fn notify_event(
    snapshot: &ExtensionSnapshot,
    event: &ExtensionEvent,
) -> Result<(), LoomError> {
    for entry in snapshot.handlers_matching(event.kind()) {
        if let Err(error) = entry.handler.handle(event, &entry.context).await {
            tracing::warn!(
                extension = %entry.context.extension_id(),
                event = event.kind().as_str(),
                error = %error,
                "extension event handler failed"
            );
        }
    }
    Ok(())
}

/// Strict scoped dispatch: calls matching handlers' `handle_scoped` in
/// registration order and stops at the first error.
pub async fn dispatch_event_with_scope(
    snapshot: &ExtensionSnapshot,
    event: &ExtensionEvent,
    scope: &ExecutionScope,
) -> Result<(), LoomError> {
    for entry in snapshot.handlers_matching(event.kind()) {
        entry
            .handler
            .handle_scoped(event, scope, &entry.context)
            .await?;
    }
    Ok(())
}

/// Scoped notification dispatch: calls matching handlers' `handle_scoped` in
/// registration order, logging and swallowing errors so every handler runs.
pub async fn notify_event_with_scope(
    snapshot: &ExtensionSnapshot,
    event: &ExtensionEvent,
    scope: &ExecutionScope,
) -> Result<(), LoomError> {
    for entry in snapshot.handlers_matching(event.kind()) {
        if let Err(error) = entry
            .handler
            .handle_scoped(event, scope, &entry.context)
            .await
        {
            tracing::warn!(
                extension = %entry.context.extension_id(),
                event = event.kind().as_str(),
                error = %error,
                "extension event handler failed"
            );
        }
    }
    Ok(())
}

/// Runs `Extension::session_start` for each loaded extension in load order,
/// then notifies `session_start` event handlers. Callback and handler errors
/// are logged and swallowed.
pub async fn run_session_start(
    snapshot: &ExtensionSnapshot,
    reason: SessionStartReason,
) -> Result<(), LoomError> {
    for entry in snapshot.extension_entries() {
        if let Some(extension) = &entry.extension {
            let mut extension = extension.lock().await;
            if let Err(error) = extension.session_start(&entry.context).await {
                tracing::warn!(
                    extension = %entry.info.id,
                    error = %error,
                    "extension session_start failed"
                );
            }
        }
    }
    notify_event(
        snapshot,
        &ExtensionEvent::SessionStart {
            reason,
            session_id: None,
            scope: None,
        },
    )
    .await
}

/// Runs `Extension::session_shutdown` for each loaded extension in load order,
/// then notifies `session_shutdown` event handlers. Callback and handler
/// errors are logged and swallowed.
pub async fn run_session_shutdown(
    snapshot: &ExtensionSnapshot,
    reason: SessionShutdownReason,
) -> Result<(), LoomError> {
    for entry in snapshot.extension_entries() {
        if let Some(extension) = &entry.extension {
            let mut extension = extension.lock().await;
            if let Err(error) = extension.session_shutdown(reason, &entry.context).await {
                tracing::warn!(
                    extension = %entry.info.id,
                    error = %error,
                    "extension session_shutdown failed"
                );
            }
        }
    }
    notify_event(snapshot, &ExtensionEvent::SessionShutdown { reason }).await
}

impl ExtensionSnapshot {
    pub async fn dispatch_event(&self, event: &ExtensionEvent) -> Result<(), LoomError> {
        dispatch_event(self, event).await
    }

    pub async fn notify_event(&self, event: &ExtensionEvent) -> Result<(), LoomError> {
        notify_event(self, event).await
    }

    pub async fn dispatch_event_with_scope(
        &self,
        event: &ExtensionEvent,
        scope: &ExecutionScope,
    ) -> Result<(), LoomError> {
        dispatch_event_with_scope(self, event, scope).await
    }

    pub async fn notify_event_with_scope(
        &self,
        event: &ExtensionEvent,
        scope: &ExecutionScope,
    ) -> Result<(), LoomError> {
        notify_event_with_scope(self, event, scope).await
    }

    pub async fn run_session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        run_session_start(self, reason).await
    }

    pub async fn run_session_shutdown(
        &self,
        reason: SessionShutdownReason,
    ) -> Result<(), LoomError> {
        run_session_shutdown(self, reason).await
    }
}
