//! Extension host: options, generation loading, lifecycle, and reload
//! fingerprints.
//!
//! Each live load publishes a complete `loom_ext::ExtensionSnapshot`
//! generation backed by one Lua actor thread. Reloads notify the old
//! generation's `session_shutdown(reload)` handlers while the old generation
//! is still current, build and publish the new generation (load-time
//! registrations and `append_entry` run against the new active generation),
//! swap `current()` before releasing the state lock, and only then dispatch
//! `session_start(reload)` on the new snapshot without holding that lock.
//! Preview uses the same load path with inert sinks and never publishes or
//! dispatches lifecycle events. Older snapshots stay valid for in-flight
//! callers and their actor exits once unreferenced.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use loom_core::LoomError;
use loom_ext::{
    BusSink, CacheSink, EntrySink, ExecutionScope, ExtensionEvent,
    ExtensionHost as LoomExtensionHost, ExtensionSnapshot, ExtensionUiBroker, HostCapabilities,
    ModelJobSink, NestedToolExecutor, RuntimeInputSink, SessionControlSink, SessionShutdownReason,
    SessionStartReason, UiDescriptorSink,
};
use loom_layout::WorkspaceLayout;
use serde_json::Value as JsonValue;

use crate::ExtensionSet;
use crate::generation::{BuiltGeneration, build_generation};
use crate::manifest::{LoadPlanItem, cleaned_extension_configs, discover, fingerprint_files};
use crate::preview::install_preview_sinks;

/// Capabilities granted to extension packages, used to evaluate manifest
/// `requires` entries of the form `category:value`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionCapabilities {
    pub modes: Vec<String>,
    pub skills: Vec<String>,
    pub features: Vec<String>,
    pub tools: Vec<String>,
}

impl ExtensionCapabilities {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_modes<I, S>(mut self, modes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.modes = modes.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_skills<I, S>(mut self, skills: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.skills = skills.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.features = features.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// Host capabilities include the standard operation tokens plus this
    /// host's modes, skills, features, and tools.
    pub fn to_host_capabilities(&self) -> HostCapabilities {
        HostCapabilities::standard()
            .with_modes(self.modes.clone())
            .with_skills(self.skills.clone())
            .with_features(self.features.clone())
            .with_tools(self.tools.clone())
    }

    /// `requirement` must be a valid capability token supported by the host.
    pub fn supports(&self, requirement: &str) -> bool {
        self.to_host_capabilities().supports(requirement)
    }
}

/// Default upper bound for one Lua callback invocation.
pub const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(30);

/// Host configuration shared across loads and reloads of an extension host.
#[derive(Clone)]
pub struct ExtensionOptions {
    pub entry_sink: Option<Arc<dyn EntrySink>>,
    pub ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    pub capabilities: ExtensionCapabilities,
    pub host_capabilities: Option<HostCapabilities>,
    pub callback_timeout: Duration,
    /// Explicit installed package directories loaded after the script
    /// directories, in order. Later registrations override earlier ones.
    pub package_dirs: Vec<PathBuf>,
    /// Explicit script directories that replace layout-derived script roots
    /// when set. Later directories override earlier registrations.
    pub script_dirs: Option<Vec<PathBuf>>,
    /// Whether the project layout extensions directory is a trusted extension
    /// source. Embedders pass their project trust flag; defaults to untrusted
    /// so workspace scripts only load after explicit opt-in.
    pub workspace_trusted: bool,
    /// Per-extension config objects keyed by extension name. The host-owned
    /// `enabled` flag is stripped before validation/injection.
    pub extension_configs: BTreeMap<String, JsonValue>,
    /// Host sink for extension runtime input requests.
    pub input_sink: Option<Arc<dyn RuntimeInputSink>>,
    /// Host sink for extension auxiliary model completion jobs.
    pub model_job_sink: Option<Arc<dyn ModelJobSink>>,
    /// Host sink for guarded session control operations.
    pub session_control_sink: Option<Arc<dyn SessionControlSink>>,
    /// Host sink for published inter-extension bus events.
    pub bus_sink: Option<Arc<dyn BusSink>>,
    /// Host sink for the persistent extension package cache.
    pub cache_sink: Option<Arc<dyn CacheSink>>,
    /// Host sink for extension UI descriptors and render descriptors.
    pub ui_descriptor_sink: Option<Arc<dyn UiDescriptorSink>>,
    /// Host sink for capability-gated nested tool execution.
    pub nested_tool_executor: Option<Arc<dyn NestedToolExecutor>>,
    /// Execution scope attached to generation contexts and lifecycle events.
    pub scope: Option<ExecutionScope>,
    /// Session id carried by lifecycle events.
    pub session_id: Option<String>,
    /// Serialized model catalog snapshot exposed to scripts as `loom.models`.
    pub model_catalog: Option<JsonValue>,
}

impl Default for ExtensionOptions {
    fn default() -> Self {
        Self {
            entry_sink: None,
            ui_broker: None,
            capabilities: ExtensionCapabilities::default(),
            host_capabilities: None,
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            package_dirs: Vec::new(),
            script_dirs: None,
            workspace_trusted: false,
            extension_configs: BTreeMap::new(),
            input_sink: None,
            model_job_sink: None,
            session_control_sink: None,
            bus_sink: None,
            cache_sink: None,
            ui_descriptor_sink: None,
            nested_tool_executor: None,
            scope: None,
            session_id: None,
            model_catalog: None,
        }
    }
}

impl ExtensionOptions {
    pub fn with_callback_timeout(mut self, timeout: Duration) -> Self {
        self.callback_timeout = timeout;
        self
    }

    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtensionUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn with_capabilities(mut self, capabilities: ExtensionCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_host_capabilities(mut self, capabilities: HostCapabilities) -> Self {
        self.host_capabilities = Some(capabilities);
        self
    }

    pub fn with_package_dirs(mut self, package_dirs: Vec<PathBuf>) -> Self {
        self.package_dirs = package_dirs;
        self
    }

    /// Replace layout-derived script roots with explicit directories.
    pub fn with_script_dirs(mut self, script_dirs: Vec<PathBuf>) -> Self {
        self.script_dirs = Some(script_dirs);
        self
    }

    /// Controls whether the project layout extensions directory is scanned and
    /// watched. Untrusted projects only load user-config extensions and
    /// explicit package directories.
    pub fn with_workspace_trusted(mut self, workspace_trusted: bool) -> Self {
        self.workspace_trusted = workspace_trusted;
        self
    }

    pub fn with_extension_configs(mut self, configs: BTreeMap<String, JsonValue>) -> Self {
        self.extension_configs = configs;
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

    pub fn with_ui_descriptor_sink(mut self, sink: Arc<dyn UiDescriptorSink>) -> Self {
        self.ui_descriptor_sink = Some(sink);
        self
    }

    pub fn with_nested_tool_executor(mut self, executor: Arc<dyn NestedToolExecutor>) -> Self {
        self.nested_tool_executor = Some(executor);
        self
    }

    pub fn with_scope(mut self, scope: ExecutionScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Supplies model metadata for `loom.models` introspection. Each entry is
    /// a serialized model info object with `id`, `provider`, `declared`, and
    /// `effective` capability fields.
    pub fn with_model_catalog(mut self, models: JsonValue) -> Self {
        self.model_catalog = Some(models);
        self
    }
}

/// Script directories in load order: the layout's user config extensions
/// directory (when configured), then the project state extensions directory
/// when the workspace is trusted. Missing directories are skipped while
/// loading.
pub fn extension_dirs(layout: &WorkspaceLayout, workspace_trusted: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config_dir) = layout.user_extensions_dir() {
        dirs.push(config_dir);
    }
    if workspace_trusted {
        dirs.push(layout.extensions_dir());
    }
    dirs
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    hash: u64,
    len: u64,
    mtime: Option<SystemTime>,
}

type Fingerprint = Vec<FileStamp>;

fn fingerprint(files: &[PathBuf]) -> Fingerprint {
    files
        .iter()
        .map(|path| {
            let mut hasher = DefaultHasher::new();
            path.to_string_lossy().hash(&mut hasher);
            match std::fs::read(path) {
                Ok(bytes) => {
                    bytes.hash(&mut hasher);
                    let mtime = std::fs::metadata(path)
                        .ok()
                        .and_then(|meta| meta.modified().ok());
                    FileStamp {
                        path: path.clone(),
                        hash: hasher.finish(),
                        len: bytes.len() as u64,
                        mtime,
                    }
                }
                Err(error) => {
                    error.kind().hash(&mut hasher);
                    FileStamp {
                        path: path.clone(),
                        hash: hasher.finish(),
                        len: 0,
                        mtime: None,
                    }
                }
            }
        })
        .collect()
}

struct HostState {
    current: Arc<ExtensionSet>,
    fingerprint: Fingerprint,
    package_dirs: Vec<PathBuf>,
    host_capabilities: HostCapabilities,
    session_id: Option<String>,
    scope: Option<ExecutionScope>,
}

fn dispatch_event(
    snapshot: &ExtensionSnapshot,
    event: &ExtensionEvent,
    scope: Option<&ExecutionScope>,
) {
    let _ = match scope {
        Some(scope) => futures::executor::block_on(snapshot.notify_event_with_scope(event, scope)),
        None => futures::executor::block_on(snapshot.notify_event(event)),
    };
}

fn notify_session_start(
    snapshot: &ExtensionSnapshot,
    reason: SessionStartReason,
    session_id: Option<&str>,
    scope: Option<&ExecutionScope>,
) {
    let event = ExtensionEvent::SessionStart {
        reason,
        session_id: session_id.map(str::to_string),
        scope: scope.cloned(),
    };
    dispatch_event(snapshot, &event, scope);
}

fn notify_session_shutdown(
    snapshot: &ExtensionSnapshot,
    reason: SessionShutdownReason,
    scope: Option<&ExecutionScope>,
) {
    dispatch_event(snapshot, &ExtensionEvent::SessionShutdown { reason }, scope);
}

fn host_capabilities_for(options: &ExtensionOptions) -> HostCapabilities {
    options
        .host_capabilities
        .clone()
        .unwrap_or_else(HostCapabilities::standard)
        .with_modes(options.capabilities.modes.clone())
        .with_skills(options.capabilities.skills.clone())
        .with_features(options.capabilities.features.clone())
        .with_tools(options.capabilities.tools.clone())
}

fn build_loom_host(
    host_capabilities: HostCapabilities,
    options: &ExtensionOptions,
) -> LoomExtensionHost {
    let mut loom_host = LoomExtensionHost::new(host_capabilities);
    if let Some(sink) = &options.entry_sink {
        loom_host = loom_host.with_entry_sink(Arc::clone(sink));
    }
    if let Some(broker) = &options.ui_broker {
        loom_host = loom_host.with_ui_broker(Arc::clone(broker));
    }
    if let Some(sink) = &options.input_sink {
        loom_host = loom_host.with_input_sink(Arc::clone(sink));
    }
    if let Some(sink) = &options.model_job_sink {
        loom_host = loom_host.with_model_job_sink(Arc::clone(sink));
    }
    if let Some(sink) = &options.session_control_sink {
        loom_host = loom_host.with_session_control_sink(Arc::clone(sink));
    }
    if let Some(sink) = &options.bus_sink {
        loom_host = loom_host.with_bus_sink(Arc::clone(sink));
    }
    if let Some(sink) = &options.cache_sink {
        loom_host = loom_host.with_cache_sink(Arc::clone(sink));
    }
    if let Some(sink) = &options.ui_descriptor_sink {
        loom_host = loom_host.with_ui_descriptor_sink(Arc::clone(sink));
    }
    if let Some(executor) = &options.nested_tool_executor {
        loom_host = loom_host.with_nested_tool_executor(Arc::clone(executor));
    }
    loom_host.with_extension_configs(cleaned_extension_configs(&options.extension_configs))
}

fn resolve_script_dirs(layout: &WorkspaceLayout, options: &ExtensionOptions) -> Vec<PathBuf> {
    options
        .script_dirs
        .clone()
        .unwrap_or_else(|| extension_dirs(layout, options.workspace_trusted))
}

/// Owns the current [`ExtensionSet`] and reloads scripts when files change.
pub struct ExtensionHost {
    layout: WorkspaceLayout,
    script_dirs: Vec<PathBuf>,
    callback_timeout: Duration,
    extension_configs: BTreeMap<String, JsonValue>,
    model_catalog: Option<JsonValue>,
    loom_host: LoomExtensionHost,
    reload_lock: Mutex<()>,
    state: RwLock<HostState>,
}

impl ExtensionHost {
    /// Loads scripts and extension packages for an explicit layout. Script
    /// roots come from [`extension_dirs`] unless `options.script_dirs` replaces
    /// them.
    pub fn load_with_layout(layout: WorkspaceLayout, options: ExtensionOptions) -> Self {
        let host_capabilities = host_capabilities_for(&options);
        let loom_host = build_loom_host(host_capabilities.clone(), &options);
        let script_dirs = resolve_script_dirs(&layout, &options);
        let plan = discover(
            &script_dirs,
            &options.package_dirs,
            &host_capabilities,
            &options.extension_configs,
        );
        let fingerprint = fingerprint(&fingerprint_files(&script_dirs, &options.package_dirs));
        let BuiltGeneration {
            snapshot: built_snapshot,
            actor,
            metadata,
            load_errors,
            sources,
            bus_subscriptions,
        } = build_generation(
            &loom_host,
            layout.workspace_root(),
            layout.config_dir(),
            plan,
            options.callback_timeout,
            options.scope.clone(),
            options.model_catalog.clone(),
        );
        let set = match loom_host.publish(built_snapshot) {
            Ok(snapshot) => Arc::new(ExtensionSet {
                snapshot,
                actor,
                metadata,
                load_errors,
                scope: options.scope.clone(),
                sources,
                bus_subscriptions,
            }),
            Err(error) => {
                drop(actor);
                let message = format!("failed to publish extension generation: {}", error.message);
                Arc::new(ExtensionSet {
                    snapshot: loom_host.current(),
                    actor: None,
                    metadata: Vec::new(),
                    load_errors: vec![crate::ExtensionError {
                        source: "loom".to_string(),
                        message,
                    }],
                    scope: options.scope.clone(),
                    sources: Vec::new(),
                    bus_subscriptions: 0,
                })
            }
        };
        let host = Self {
            layout,
            script_dirs,
            callback_timeout: options.callback_timeout,
            extension_configs: options.extension_configs,
            model_catalog: options.model_catalog,
            loom_host,
            reload_lock: Mutex::new(()),
            state: RwLock::new(HostState {
                current: set,
                fingerprint,
                package_dirs: options.package_dirs,
                host_capabilities,
                session_id: options.session_id,
                scope: options.scope,
            }),
        };
        let (session_id, scope) = host.lifecycle_scope();
        let snapshot = host.current().snapshot();
        notify_session_start(
            &snapshot,
            SessionStartReason::Initial,
            session_id.as_deref(),
            scope.as_ref(),
        );
        host
    }

    /// Builds a candidate generation for validation without publishing it,
    /// dispatching lifecycle callbacks, or invoking real host sinks.
    pub fn preview_with_layout(
        layout: WorkspaceLayout,
        mut options: ExtensionOptions,
    ) -> Arc<ExtensionSnapshot> {
        install_preview_sinks(&mut options);
        let host_capabilities = host_capabilities_for(&options);
        let loom_host = build_loom_host(host_capabilities.clone(), &options);
        let script_dirs = resolve_script_dirs(&layout, &options);
        let plan = discover(
            &script_dirs,
            &options.package_dirs,
            &host_capabilities,
            &options.extension_configs,
        );
        let BuiltGeneration {
            snapshot, actor, ..
        } = build_generation(
            &loom_host,
            layout.workspace_root(),
            layout.config_dir(),
            plan,
            options.callback_timeout,
            options.scope.clone(),
            options.model_catalog.clone(),
        );
        drop(actor);
        Arc::new(snapshot)
    }

    pub fn current(&self) -> Arc<ExtensionSet> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .clone()
    }

    pub fn host_capabilities(&self) -> HostCapabilities {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .host_capabilities
            .clone()
    }

    /// Updates the session id and execution scope used by future lifecycle
    /// dispatches and rebuilt generations.
    pub fn set_session_scope(&self, session_id: String, scope: ExecutionScope) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.session_id = Some(session_id);
        state.scope = Some(scope);
    }

    fn lifecycle_scope(&self) -> (Option<String>, Option<ExecutionScope>) {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let session_id = state
            .session_id
            .clone()
            .or_else(|| state.scope.as_ref().map(|scope| scope.session_id.clone()));
        (session_id, state.scope.clone())
    }

    /// Clears all generation-scoped ephemeral extension state.
    pub fn clear_ephemeral(&self) {
        self.loom_host
            .ephemeral_store()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    /// Dispatches `session_start` lifecycle events to the current generation.
    pub fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        let snapshot = self.current().snapshot();
        let (session_id, scope) = self.lifecycle_scope();
        notify_session_start(&snapshot, reason, session_id.as_deref(), scope.as_ref());
        Ok(())
    }

    /// Dispatches `session_shutdown` lifecycle events to the current generation.
    pub fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError> {
        let snapshot = self.current().snapshot();
        let (_, scope) = self.lifecycle_scope();
        notify_session_shutdown(&snapshot, reason, scope.as_ref());
        Ok(())
    }

    /// Rebuilds and swaps the extension set only when script or resource files
    /// changed.
    pub fn reload_if_changed(&self) -> bool {
        let _reload = self.reload_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (package_dirs, host_capabilities, current_fingerprint) = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            (
                state.package_dirs.clone(),
                state.host_capabilities.clone(),
                state.fingerprint.clone(),
            )
        };
        let fingerprint = fingerprint(&fingerprint_files(&self.script_dirs, &package_dirs));
        if current_fingerprint == fingerprint {
            return false;
        }
        let plan = discover(
            &self.script_dirs,
            &package_dirs,
            &host_capabilities,
            &self.extension_configs,
        );
        self.swap(plan, fingerprint, package_dirs, host_capabilities);
        true
    }

    /// Unconditionally builds a fresh extension set and swaps it in.
    pub fn reload(&self) -> Arc<ExtensionSet> {
        let _reload = self.reload_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (package_dirs, host_capabilities) = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            (state.package_dirs.clone(), state.host_capabilities.clone())
        };
        let plan = discover(
            &self.script_dirs,
            &package_dirs,
            &host_capabilities,
            &self.extension_configs,
        );
        let fingerprint = fingerprint(&fingerprint_files(&self.script_dirs, &package_dirs));
        self.swap(plan, fingerprint, package_dirs, host_capabilities)
    }

    /// Rebuilds the host for a changed installed package set while preserving
    /// the documented reload lifecycle: the outgoing generation receives
    /// `session_shutdown(reload)` while it is still current, the new generation
    /// is built and published with the new package directories and host
    /// capabilities, `current()` swaps before the new generation receives
    /// `session_start(reload)`, and host getters stay lock-free across
    /// lifecycle callbacks.
    pub fn reload_with_package_dirs(
        &self,
        package_dirs: Vec<PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSet> {
        let _reload = self.reload_lock.lock().unwrap_or_else(|e| e.into_inner());
        let host_capabilities = host_capabilities.unwrap_or_else(|| {
            self.state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .host_capabilities
                .clone()
        });
        let plan = discover(
            &self.script_dirs,
            &package_dirs,
            &host_capabilities,
            &self.extension_configs,
        );
        let fingerprint = fingerprint(&fingerprint_files(&self.script_dirs, &package_dirs));
        self.swap(plan, fingerprint, package_dirs, host_capabilities)
    }

    fn swap(
        &self,
        plan: Vec<LoadPlanItem>,
        fingerprint: Fingerprint,
        package_dirs: Vec<PathBuf>,
        host_capabilities: HostCapabilities,
    ) -> Arc<ExtensionSet> {
        let (old_snapshot, old_scope, old_capabilities) = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(&state.current.snapshot),
                state.scope.clone(),
                state.host_capabilities.clone(),
            )
        };
        // Shut down the outgoing generation while it is still current and
        // before advancing the active build generation. Host getters stay
        // readable because no state lock is held across callbacks.
        notify_session_shutdown(
            &old_snapshot,
            SessionShutdownReason::Reload,
            old_scope.as_ref(),
        );
        // Capability changes for a new package set apply only to the incoming
        // generation, after the outgoing generation finished shutting down.
        self.loom_host
            .set_host_capabilities(host_capabilities.clone());
        let scope = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .scope
            .clone();
        let built = build_generation(
            &self.loom_host,
            self.layout.workspace_root(),
            self.layout.config_dir(),
            plan,
            self.callback_timeout,
            scope.clone(),
            self.model_catalog.clone(),
        );
        let BuiltGeneration {
            snapshot: built_snapshot,
            actor,
            metadata,
            load_errors,
            sources,
            bus_subscriptions,
        } = built;
        let published = self.loom_host.publish(built_snapshot);
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        match published {
            Ok(snapshot) => {
                let set = Arc::new(ExtensionSet {
                    snapshot,
                    actor,
                    metadata,
                    load_errors,
                    scope,
                    sources,
                    bus_subscriptions,
                });
                let session_id = state
                    .session_id
                    .clone()
                    .or_else(|| state.scope.as_ref().map(|scope| scope.session_id.clone()));
                let start_scope = state.scope.clone();
                state.current = Arc::clone(&set);
                state.fingerprint = fingerprint;
                state.package_dirs = package_dirs;
                state.host_capabilities = host_capabilities;
                drop(state);
                // Swap is complete before start callbacks run so new
                // session_start handlers observe the new generation.
                notify_session_start(
                    &set.snapshot,
                    SessionStartReason::Reload,
                    session_id.as_deref(),
                    start_scope.as_ref(),
                );
                set
            }
            Err(error) => {
                drop(actor);
                self.loom_host.set_host_capabilities(old_capabilities);
                let message = format!("failed to publish extension generation: {}", error.message);
                let old = Arc::clone(&state.current);
                let mut errors = old.load_errors.clone();
                errors.push(crate::ExtensionError {
                    source: "loom".to_string(),
                    message,
                });
                let fallback = Arc::new(ExtensionSet {
                    snapshot: Arc::clone(&old.snapshot),
                    actor: old.actor.clone(),
                    metadata: old.metadata.clone(),
                    load_errors: errors,
                    scope: old.scope.clone(),
                    sources: old.sources.clone(),
                    bus_subscriptions: old.bus_subscriptions,
                });
                state.current = Arc::clone(&fallback);
                drop(state);
                fallback
            }
        }
    }
}

impl Drop for ExtensionHost {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = self.session_shutdown(SessionShutdownReason::Shutdown);
        }
    }
}
