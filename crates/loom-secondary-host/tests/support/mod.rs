#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Hook, LoomError, Message, Middleware, ModelCallNext, ModelEvent, ModelProvider, ModelRequest,
    ModelStream, PromptSection, Tool, ToolAnnotations, ToolContext, ToolOrigin, ToolResult,
};
use loom_ext::{
    AgentKind, CommandInfo, ExecutionScope, ExtensionHost, ExtensionHostError,
    ExtensionHostFactory, ExtensionHostInfo, ExtensionHostRequest, ExtensionRuntimeHost,
    ExtensionSnapshot, HostCapabilities, NestedToolExecutor, ScopedExtensionRuntime,
    SessionShutdownReason, SessionStartReason,
};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, ResolvedModel, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, build_catalog, no_env, resolve_model,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::Value;
use tempfile::TempDir;

pub const STATE_DIR_NAME: &str = ".secondary-state";

pub fn execution_scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("host-model".to_string()),
        trigger: Some("user".to_string()),
        background_work: Default::default(),
        host: Default::default(),
    }
}

/// Writes a static package manifest, entry, and skill under `dir`.
pub fn write_host_package(dir: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "name = \"{name}\"\nversion = \"1.0.0\"\napi_version = \"1\"\nentry = \"main.lua\"\nskills = [\"skills/{name}.md\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("main.lua"), "-- package\n").unwrap();
    let skill = dir.join(format!("skills/{name}.md"));
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        &skill,
        format!("---\nname: {name}-skill\ndescription: {name} skill\n---\n{name} body.\n"),
    )
    .unwrap();
    dir.to_path_buf()
}

pub struct HostEnv {
    pub dir: TempDir,
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub store: Arc<MemorySessionStore>,
    pub blob: Arc<MemoryBlobStore>,
}

impl HostEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        Self {
            dir,
            workspace,
            config_dir,
            store: Arc::new(MemorySessionStore::new()),
            blob: Arc::new(MemoryBlobStore::new()),
        }
    }

    pub fn paths(&self) -> SessionPaths {
        SessionPaths::new(&self.workspace, STATE_DIR_NAME).with_config_dir(&self.config_dir)
    }

    pub fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .with_blob_store(self.blob.clone())
    }

    pub fn resolved(&self, config: &RuntimeConfig, model: &str) -> ResolvedModel {
        let catalog = build_catalog(config);
        resolve_model(
            config,
            &catalog,
            &EnvKeys::new(
                "SECONDARY_MODEL",
                "SECONDARY_PROVIDER",
                "SECONDARY_BASE_URL",
            ),
            model,
            &no_env,
        )
        .unwrap()
    }

    pub fn start(
        &self,
        config: RuntimeConfig,
        model: &str,
        provider: Option<Arc<dyn loom_core::ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        let resolved = self.resolved(&config, model);
        RuntimeSession::new(self.paths(), config, resolved, provider, options, hooks).unwrap()
    }
}

pub fn host_config(model: &str, permission_mode: Option<&str>) -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some(model.to_string()),
        permission_mode: permission_mode.map(str::to_string),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "host-openai".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("HOST_API_KEY".to_string()),
            prompt_cache: None,
            request_flavor: None,
            models: vec![ProviderModelConfig {
                id: model.to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                ..ProviderModelConfig::default()
            }],
        },
    );
    config
}

pub struct HostTool {
    pub name: &'static str,
    pub result: String,
    pub annotations: ToolAnnotations,
}

impl HostTool {
    pub fn new(name: &'static str, result: impl Into<String>) -> Self {
        Self {
            name,
            result: result.into(),
            annotations: ToolAnnotations::default(),
        }
    }

    pub fn annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }
}

#[async_trait]
impl Tool for HostTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "secondary host test tool"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.result.clone())
    }
}

pub struct HostPromptHook;

#[async_trait]
impl Hook for HostPromptHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "host-hook",
            "Host Hook",
            "secondary host hook prompt",
        ));
        Ok(())
    }
}

pub struct CountingMiddleware {
    pub calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Middleware for CountingMiddleware {
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        next(request).await
    }
}

pub fn extension_manifest(name: &str) -> loom_ext::ExtensionManifest {
    loom_ext::ExtensionManifest {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: loom_ext::STANDARD_CAPABILITIES
            .iter()
            .map(|token| (*token).to_string())
            .collect(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

/// Builds a snapshot with one extension registered through a harness-only
/// `ExtensionHost`, without request sinks attached.
pub fn snapshot_with_extension<F>(id: &str, name: &str, setup: F) -> Arc<ExtensionSnapshot>
where
    F: FnOnce(&mut loom_ext::ExtensionApi<'_>),
{
    let host = ExtensionHost::new(HostCapabilities::standard());
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(id, extension_manifest(name))
            .unwrap();
        setup(&mut api);
    }
    builder.publish().unwrap()
}

/// Builds an `ExtensionHost` wired to the sinks supplied by the runtime in an
/// `ExtensionHostRequest`, matching how a real host would load extensions.
pub fn extension_host_with_request_sinks(request: &ExtensionHostRequest) -> ExtensionHost {
    let mut host = ExtensionHost::new(request.host_capabilities.clone());
    if let Some(sink) = &request.entry_sink {
        host = host.with_entry_sink(sink.clone());
    }
    if let Some(broker) = &request.ui_broker {
        host = host.with_ui_broker(broker.clone());
    }
    if let Some(sink) = &request.ui_descriptor_sink {
        host = host.with_ui_descriptor_sink(sink.clone());
    }
    if let Some(sink) = &request.input_sink {
        host = host.with_input_sink(sink.clone());
    }
    if let Some(sink) = &request.model_job_sink {
        host = host.with_model_job_sink(sink.clone());
    }
    if let Some(sink) = &request.session_control_sink {
        host = host.with_session_control_sink(sink.clone());
    }
    if let Some(sink) = &request.bus_sink {
        host = host.with_bus_sink(sink.clone());
    }
    if let Some(sink) = &request.cache_sink {
        host = host.with_cache_sink(sink.clone());
    }
    if let Some(executor) = &request.nested_tool_executor {
        host = host.with_nested_tool_executor(executor.clone());
    }
    host.with_extension_configs(request.extension_configs.clone())
}

struct SnapshotScoped {
    snapshot: Arc<ExtensionSnapshot>,
}

impl ScopedExtensionRuntime for SnapshotScoped {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.snapshot.tools()
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.snapshot.tools_with_origins()
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        self.snapshot.hooks()
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        self.snapshot.middlewares()
    }
}

/// Harness-only `ExtensionRuntimeHost` serving one published snapshot.
pub struct SnapshotHost {
    snapshot: Arc<ExtensionSnapshot>,
    capabilities: HostCapabilities,
    calls: AtomicUsize,
}

impl SnapshotHost {
    pub fn new(snapshot: Arc<ExtensionSnapshot>, capabilities: HostCapabilities) -> Self {
        Self {
            snapshot,
            capabilities,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ExtensionRuntimeHost for SnapshotHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.snapshot.clone()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        self.snapshot
            .extensions()
            .into_iter()
            .map(|info| ExtensionHostInfo {
                id: info.id.as_str().to_string(),
                name: info.name,
                version: info.version,
                source: "harness-fixture".to_string(),
                api_version: Some("1".to_string()),
                capabilities: Vec::new(),
                errors: Vec::new(),
            })
            .collect()
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        self.snapshot
            .errors()
            .into_iter()
            .map(|error| ExtensionHostError {
                source: error
                    .extension_id
                    .as_ref()
                    .map(|id| id.as_str().to_string())
                    .unwrap_or_else(|| "harness-fixture".to_string()),
                message: error.message,
            })
            .collect()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn host_capabilities(&self) -> HostCapabilities {
        self.capabilities.clone()
    }

    fn set_session_scope(&self, _session_id: String, _scope: ExecutionScope) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }

    fn clear_ephemeral(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }

    fn session_start(&self, _reason: SessionStartReason) -> Result<(), LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn session_shutdown(&self, _reason: SessionShutdownReason) -> Result<(), LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn reload_if_changed(&self) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        false
    }

    fn reload(&self) -> Arc<ExtensionSnapshot> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.snapshot.clone()
    }

    fn reload_with_package_dirs(
        &self,
        _package_dirs: Vec<PathBuf>,
        _host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.snapshot.clone()
    }

    fn scoped(&self, _scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Arc::new(SnapshotScoped {
            snapshot: self.snapshot.clone(),
        })
    }

    fn scoped_with_nested_executor(
        &self,
        scope: ExecutionScope,
        _executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped(scope)
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.snapshot.providers()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        self.snapshot.command_infos()
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        self.snapshot.run_command_scoped(name, args, &scope).await
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn loom_resources::ResourceDiscoveryHook>> {
        Vec::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedHostRequest {
    pub workspace_root: PathBuf,
    pub state_dir: PathBuf,
    pub state_dir_name: String,
    pub config_dir: Option<PathBuf>,
    pub session_id: String,
    pub extension_configs: BTreeMap<String, Value>,
    pub package_dirs: Vec<PathBuf>,
    pub workspace_trusted: bool,
    pub host_capabilities: HostCapabilities,
    pub has_entry_sink: bool,
    pub has_ui_descriptor_sink: bool,
    pub has_input_sink: bool,
    pub has_model_job_sink: bool,
    pub has_nested_tool_executor: bool,
    pub has_session_control_sink: bool,
    pub has_bus_sink: bool,
    pub has_cache_sink: bool,
}

impl CapturedHostRequest {
    fn from_request(request: &ExtensionHostRequest) -> Self {
        Self {
            workspace_root: request.layout.workspace_root().to_path_buf(),
            state_dir: request.layout.state_dir(),
            state_dir_name: request.layout.state_dir_name().to_string(),
            config_dir: request.layout.config_dir().map(PathBuf::from),
            session_id: request.session_id.clone(),
            extension_configs: request.extension_configs.clone(),
            package_dirs: request.package_dirs.clone(),
            workspace_trusted: request.workspace_trusted,
            host_capabilities: request.host_capabilities.clone(),
            has_entry_sink: request.entry_sink.is_some(),
            has_ui_descriptor_sink: request.ui_descriptor_sink.is_some(),
            has_input_sink: request.input_sink.is_some(),
            has_model_job_sink: request.model_job_sink.is_some(),
            has_nested_tool_executor: request.nested_tool_executor.is_some(),
            has_session_control_sink: request.session_control_sink.is_some(),
            has_bus_sink: request.bus_sink.is_some(),
            has_cache_sink: request.cache_sink.is_some(),
        }
    }
}

type SnapshotBuilder = dyn Fn(&ExtensionHostRequest) -> Arc<ExtensionSnapshot> + Send + Sync;

/// Factory that builds the request-dependent snapshot through `build` and
/// wraps it in a [`SnapshotHost`], recording every creation request.
pub struct SnapshotFactory {
    build: Box<SnapshotBuilder>,
    requests: Mutex<Vec<CapturedHostRequest>>,
    created: AtomicUsize,
}

impl SnapshotFactory {
    pub fn new<F>(build: F) -> Self
    where
        F: Fn(&ExtensionHostRequest) -> Arc<ExtensionSnapshot> + Send + Sync + 'static,
    {
        Self {
            build: Box::new(build),
            requests: Mutex::new(Vec::new()),
            created: AtomicUsize::new(0),
        }
    }

    pub fn requests(&self) -> Vec<CapturedHostRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn created(&self) -> usize {
        self.created.load(Ordering::SeqCst)
    }
}

impl ExtensionHostFactory for SnapshotFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedHostRequest::from_request(&request));
        let snapshot = (self.build)(&request);
        Ok(Arc::new(SnapshotHost::new(
            snapshot,
            request.host_capabilities.clone(),
        )))
    }
}

/// Provider that yields one partial delta and then blocks until the turn is
/// cancelled; flipping `set_hanging(false)` makes it complete immediately.
pub struct HangingProvider {
    hang: AtomicBool,
    requests: Mutex<Vec<ModelRequest>>,
}

impl HangingProvider {
    pub fn new() -> Self {
        Self {
            hang: AtomicBool::new(true),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn set_hanging(&self, hanging: bool) {
        self.hang.store(hanging, Ordering::SeqCst);
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

impl ModelProvider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        if self.hang.load(Ordering::SeqCst) {
            futures::stream::once(async {
                ModelEvent::TextDelta {
                    index: 0,
                    delta: "partial".to_string(),
                }
            })
            .chain(futures::stream::pending())
            .boxed()
        } else {
            futures::stream::once(async {
                ModelEvent::Message(Message::assistant_text("completed"))
            })
            .boxed()
        }
    }
}
