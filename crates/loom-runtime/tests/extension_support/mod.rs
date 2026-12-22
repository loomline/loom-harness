#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    AgentEvent, ErrorKind, Hook, LoomError, Message, Middleware, ModelProvider, ModelRequest,
    ModelStream, PromptSection, SystemPrompt, SystemPromptNext, Tool, ToolContext, ToolOrigin,
    ToolResult, UserInputBroker,
};
use loom_ext::{
    AgentKind, BusHandler, BusSink, CacheSink, CommandInfo, ExecutionScope, ExtensionContext,
    ExtensionEvent, ExtensionHost, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionManifest, ExtensionRuntimeHost, ExtensionSnapshot, Generation,
    HostCapabilities, NestedToolExecutor, RuntimeInputRequest, STANDARD_CAPABILITIES,
    ScopedExtensionRuntime, SessionMutation, SessionMutationDecision, SessionMutationHandler,
    SessionShutdownReason, SessionStartReason, SettledHandler,
};
use loom_packages::{
    LockedPackage, Lockfile, PackageResult, PackageValidator, package_tree_digest,
};
use loom_resources::{
    DiscoveredResources, PromptContribution, ResourceDiscoveryContext, ResourceDiscoveryHook,
    ResourceFilterSet, ResourceSet, SkillContribution,
};
use serde_json::{Value, json};

pub fn manifest(name: &str) -> ExtensionManifest {
    ExtensionManifest {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: STANDARD_CAPABILITIES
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

pub fn snapshot_with_extension<F>(id: &str, generation: u64, setup: F) -> Arc<ExtensionSnapshot>
where
    F: FnOnce(&mut loom_ext::ExtensionApi<'_>),
{
    let host = ExtensionHost::new(HostCapabilities::standard());
    for _ in 1..generation {
        let builder = host.begin_generation();
        builder.publish().unwrap();
    }
    let mut builder = host.begin_generation();
    {
        let mut api = builder.begin_extension(id, manifest(id)).unwrap();
        setup(&mut api);
    }
    builder.publish().unwrap()
}

pub fn empty_snapshot(generation: u64) -> Arc<ExtensionSnapshot> {
    Arc::new(ExtensionSnapshot::empty(Generation::new(generation)))
}

pub fn execution_scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("test-model".to_string()),
        trigger: Some("user".to_string()),
        background_work: Default::default(),
        host: BTreeMap::new(),
    }
}

pub struct NamedTool {
    name: &'static str,
}

impl NamedTool {
    pub fn new(name: &'static str) -> Self {
        Self { name }
    }
}

#[async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "support test tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("{}:ok", self.name))
    }
}

struct MarkerHook;

#[async_trait]
impl Hook for MarkerHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "ext-marker-hook",
            "Extension Hook",
            "marker-hook",
        ));
        Ok(())
    }
}

struct MarkerMiddleware;

#[async_trait]
impl Middleware for MarkerMiddleware {
    async fn system_prompt(
        &self,
        mut prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        prompt.sections.push(PromptSection::new(
            "ext-marker-middleware",
            "Extension Middleware",
            "marker-middleware",
        ));
        next(prompt).await
    }
}

struct MarkerScoped {
    marker: bool,
}

impl ScopedExtensionRuntime for MarkerScoped {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if self.marker {
            vec![Arc::new(NamedTool::new("ext-marker-tool"))]
        } else {
            Vec::new()
        }
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.tools()
            .into_iter()
            .map(|tool| (tool, ToolOrigin::extension("fake-ext")))
            .collect()
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        if self.marker {
            vec![Arc::new(MarkerHook)]
        } else {
            Vec::new()
        }
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        if self.marker {
            vec![Arc::new(MarkerMiddleware)]
        } else {
            Vec::new()
        }
    }
}

pub struct RecordingHost {
    snapshot: Mutex<Arc<ExtensionSnapshot>>,
    next_snapshot: Mutex<Option<Arc<ExtensionSnapshot>>>,
    capabilities: HostCapabilities,
    marker: bool,
    changed: AtomicBool,
    log: Mutex<Vec<String>>,
    scopes: Mutex<Vec<ExecutionScope>>,
    discovery_hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
    start_error: Mutex<Option<String>>,
    reload_package_dirs: Mutex<Vec<Vec<PathBuf>>>,
    reload_capabilities: Mutex<Vec<Option<HostCapabilities>>>,
}

impl RecordingHost {
    pub fn new(snapshot: Arc<ExtensionSnapshot>) -> Self {
        Self::with_capabilities(snapshot, HostCapabilities::standard())
    }

    pub fn with_capabilities(
        snapshot: Arc<ExtensionSnapshot>,
        capabilities: HostCapabilities,
    ) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
            next_snapshot: Mutex::new(None),
            capabilities,
            marker: true,
            changed: AtomicBool::new(false),
            log: Mutex::new(Vec::new()),
            scopes: Mutex::new(Vec::new()),
            discovery_hooks: Vec::new(),
            start_error: Mutex::new(None),
            reload_package_dirs: Mutex::new(Vec::new()),
            reload_capabilities: Mutex::new(Vec::new()),
        }
    }

    pub fn with_discovery_hook(mut self, hook: Arc<dyn ResourceDiscoveryHook>) -> Self {
        self.discovery_hooks.push(hook);
        self
    }

    pub fn without_marker(mut self) -> Self {
        self.marker = false;
        self
    }

    pub fn set_start_error(&self, message: Option<&str>) {
        *lock(&self.start_error) = message.map(str::to_string);
    }

    pub fn set_next_snapshot(&self, snapshot: Arc<ExtensionSnapshot>) {
        *lock(&self.next_snapshot) = Some(snapshot);
    }

    pub fn mark_changed(&self) {
        self.changed.store(true, Ordering::SeqCst);
    }

    pub fn log(&self) -> Vec<String> {
        lock(&self.log).clone()
    }

    pub fn scopes(&self) -> Vec<ExecutionScope> {
        lock(&self.scopes).clone()
    }

    pub fn reload_package_dirs(&self) -> Vec<Vec<PathBuf>> {
        lock(&self.reload_package_dirs).clone()
    }

    pub fn reload_capabilities(&self) -> Vec<Option<HostCapabilities>> {
        lock(&self.reload_capabilities).clone()
    }

    pub fn count_logged(&self, needle: &str) -> usize {
        lock(&self.log)
            .iter()
            .filter(|entry| entry.contains(needle))
            .count()
    }

    fn record(&self, entry: impl Into<String>) {
        lock(&self.log).push(entry.into());
    }

    fn advance(&self) -> Arc<ExtensionSnapshot> {
        let next = lock(&self.next_snapshot).take();
        let mut guard = lock(&self.snapshot);
        let snapshot = next.unwrap_or_else(|| {
            let generation = guard.generation().get() + 1;
            empty_snapshot(generation)
        });
        *guard = snapshot.clone();
        snapshot
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[async_trait]
impl ExtensionRuntimeHost for RecordingHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        lock(&self.snapshot).clone()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        self.snapshot()
            .extensions()
            .into_iter()
            .map(|info| ExtensionHostInfo {
                id: info.id.as_str().to_string(),
                name: info.name,
                version: info.version,
                source: "test-extension".to_string(),
                api_version: Some("1".to_string()),
                capabilities: Vec::new(),
                errors: Vec::new(),
            })
            .collect()
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        self.snapshot()
            .errors()
            .into_iter()
            .map(|error| ExtensionHostError {
                source: error
                    .extension_id
                    .as_ref()
                    .map(|id| id.as_str().to_string())
                    .unwrap_or_else(|| "test-extension".to_string()),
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

    fn set_session_scope(&self, session_id: String, scope: ExecutionScope) {
        self.record(format!(
            "set_session_scope:{session_id}:{}:{}",
            scope.session_id, scope.agent_id
        ));
        lock(&self.scopes).push(scope);
    }

    fn clear_ephemeral(&self) {
        self.record("clear_ephemeral");
    }

    fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        self.record(format!("session_start:{reason:?}"));
        if let Some(message) = lock(&self.start_error).clone() {
            return Err(LoomError::new(ErrorKind::InvalidRequest, message));
        }
        Ok(())
    }

    fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError> {
        self.record(format!("session_shutdown:{reason:?}"));
        Ok(())
    }

    fn reload_if_changed(&self) -> bool {
        self.record("reload_if_changed");
        if self.changed.swap(false, Ordering::SeqCst) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn reload(&self) -> Arc<ExtensionSnapshot> {
        self.record("reload");
        self.advance()
    }

    fn reload_with_package_dirs(
        &self,
        package_dirs: Vec<PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        self.record(format!("reload_with_package_dirs:{}", package_dirs.len()));
        lock(&self.reload_package_dirs).push(package_dirs);
        lock(&self.reload_capabilities).push(host_capabilities);
        self.advance()
    }

    fn scoped(&self, scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        self.record(format!("scoped:{}:{}", scope.session_id, scope.agent_id));
        Arc::new(MarkerScoped {
            marker: self.marker,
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
        self.snapshot().providers()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        self.snapshot().command_infos()
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        self.snapshot().run_command_scoped(name, args, &scope).await
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        self.discovery_hooks.clone()
    }
}

#[derive(Clone)]
pub struct CapturedRequest {
    pub session_id: String,
    pub scope: ExecutionScope,
    pub workspace: PathBuf,
    pub state_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub extension_configs: BTreeMap<String, Value>,
    pub host_capabilities: HostCapabilities,
    pub package_dirs: Vec<PathBuf>,
    pub workspace_trusted: bool,
    pub has_model_catalog: bool,
    pub has_entry_sink: bool,
    pub has_ui_broker: bool,
    pub has_ui_descriptor_sink: bool,
    pub has_input_sink: bool,
    pub has_model_job_sink: bool,
    pub has_nested_tool_executor: bool,
    pub has_session_control_sink: bool,
    pub bus_sink: Option<Arc<dyn BusSink>>,
    pub cache_sink: Option<Arc<dyn CacheSink>>,
}

pub struct RecordingFactory {
    snapshot: Mutex<Option<Arc<ExtensionSnapshot>>>,
    preview: Mutex<Option<Arc<ExtensionSnapshot>>>,
    hosts: Mutex<Vec<Arc<RecordingHost>>>,
    captured: Mutex<Vec<CapturedRequest>>,
    preview_requests: Mutex<Vec<CapturedRequest>>,
    create_calls: AtomicUsize,
    preview_calls: AtomicUsize,
}

impl RecordingFactory {
    pub fn new(snapshot: Arc<ExtensionSnapshot>) -> Self {
        Self {
            snapshot: Mutex::new(Some(snapshot)),
            preview: Mutex::new(None),
            hosts: Mutex::new(Vec::new()),
            captured: Mutex::new(Vec::new()),
            preview_requests: Mutex::new(Vec::new()),
            create_calls: AtomicUsize::new(0),
            preview_calls: AtomicUsize::new(0),
        }
    }

    pub fn empty() -> Self {
        Self::new(empty_snapshot(1))
    }

    pub fn with_preview(self, snapshot: Arc<ExtensionSnapshot>) -> Self {
        *lock(&self.preview) = Some(snapshot);
        self
    }

    pub fn captured(&self) -> Vec<CapturedRequest> {
        lock(&self.captured).clone()
    }

    pub fn preview_requests(&self) -> Vec<CapturedRequest> {
        lock(&self.preview_requests).clone()
    }

    pub fn hosts(&self) -> Vec<Arc<RecordingHost>> {
        lock(&self.hosts).clone()
    }

    pub fn create_calls(&self) -> usize {
        self.create_calls.load(Ordering::SeqCst)
    }

    pub fn preview_calls(&self) -> usize {
        self.preview_calls.load(Ordering::SeqCst)
    }
}

fn capture_request(request: &ExtensionHostRequest) -> CapturedRequest {
    CapturedRequest {
        session_id: request.session_id.clone(),
        scope: request.scope.clone(),
        workspace: request.layout.workspace_root().to_path_buf(),
        state_dir: request.layout.state_dir(),
        config_dir: request.layout.config_dir().map(PathBuf::from),
        extension_configs: request.extension_configs.clone(),
        host_capabilities: request.host_capabilities.clone(),
        package_dirs: request.package_dirs.clone(),
        workspace_trusted: request.workspace_trusted,
        has_model_catalog: request.model_catalog.is_some(),
        has_entry_sink: request.entry_sink.is_some(),
        has_ui_broker: request.ui_broker.is_some(),
        has_ui_descriptor_sink: request.ui_descriptor_sink.is_some(),
        has_input_sink: request.input_sink.is_some(),
        has_model_job_sink: request.model_job_sink.is_some(),
        has_nested_tool_executor: request.nested_tool_executor.is_some(),
        has_session_control_sink: request.session_control_sink.is_some(),
        bus_sink: request.bus_sink.clone(),
        cache_sink: request.cache_sink.clone(),
    }
}

impl ExtensionHostFactory for RecordingFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        let snapshot = lock(&self.snapshot)
            .clone()
            .unwrap_or_else(|| empty_snapshot(1));
        let host = Arc::new(RecordingHost::with_capabilities(
            snapshot,
            request.host_capabilities.clone(),
        ));
        lock(&self.hosts).push(host.clone());
        lock(&self.captured).push(capture_request(&request));
        Ok(host)
    }

    fn preview(&self, request: &ExtensionHostRequest) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        self.preview_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.preview_requests).push(capture_request(request));
        if let Some(snapshot) = lock(&self.preview).clone() {
            return Ok(snapshot);
        }
        Ok(Arc::new(ExtensionSnapshot::empty(Generation::new(0))))
    }
}

pub struct RecordingDiscoveryHook {
    pub contexts: Mutex<Vec<ResourceDiscoveryContext>>,
    pub calls: AtomicUsize,
    pub delay_ms: u64,
}

impl RecordingDiscoveryHook {
    pub fn new() -> Self {
        Self {
            contexts: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            delay_ms: 0,
        }
    }

    pub fn with_delay(delay_ms: u64) -> Self {
        Self {
            delay_ms,
            ..Self::new()
        }
    }
}

#[async_trait]
impl ResourceDiscoveryHook for RecordingDiscoveryHook {
    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        lock(&self.contexts).push(context.clone());
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(DiscoveredResources {
            skills: vec![SkillContribution {
                name: "hook-skill".to_string(),
                description: "Hook skill".to_string(),
                body: "Hook body.".to_string(),
            }],
            templates: vec![PromptContribution {
                name: "hook-template".to_string(),
                description: Some("Hook template".to_string()),
                body: "Hook $1".to_string(),
            }],
            themes: Vec::new(),
        })
    }
}

pub struct RecordingUserInput {
    pub prompts: Mutex<Vec<String>>,
    answer: String,
}

impl RecordingUserInput {
    pub fn new(answer: impl Into<String>) -> Self {
        Self {
            prompts: Mutex::new(Vec::new()),
            answer: answer.into(),
        }
    }
}

#[async_trait]
impl UserInputBroker for RecordingUserInput {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError> {
        lock(&self.prompts).push(prompt.to_string());
        Ok(self.answer.clone())
    }
}

#[derive(Default)]
pub struct RecordingSerializer {
    pub calls: AtomicUsize,
}

impl loom_app_server::ChildEventSerializer for RecordingSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        run();
    }
}

pub struct RecordingValidator {
    pub calls: Mutex<Vec<String>>,
}

impl RecordingValidator {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl PackageValidator for RecordingValidator {
    fn validate(
        &self,
        manifest: &loom_ext::abi::AbiManifest,
        _package_dir: &Path,
    ) -> PackageResult<()> {
        lock(&self.calls).push(manifest.name.clone());
        Ok(())
    }
}

pub struct RecordingMutation {
    pub mutations: Mutex<Vec<SessionMutation>>,
    veto: Option<String>,
    pub delay_ms: u64,
}

impl RecordingMutation {
    pub fn continuing() -> Self {
        Self {
            mutations: Mutex::new(Vec::new()),
            veto: None,
            delay_ms: 0,
        }
    }

    pub fn vetoing(reason: impl Into<String>) -> Self {
        Self {
            mutations: Mutex::new(Vec::new()),
            veto: Some(reason.into()),
            delay_ms: 0,
        }
    }

    pub fn with_delay(mut self, delay_ms: u64) -> Self {
        self.delay_ms = delay_ms;
        self
    }
}

#[async_trait]
impl SessionMutationHandler for RecordingMutation {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        _ctx: &ExtensionContext,
    ) -> Result<SessionMutationDecision, LoomError> {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        lock(&self.mutations).push(mutation.clone());
        Ok(match &self.veto {
            Some(reason) => SessionMutationDecision::Veto(reason.clone()),
            None => SessionMutationDecision::Continue,
        })
    }
}

pub struct RecordingSettled {
    pub seen: Mutex<Vec<String>>,
    pub request: Option<RuntimeInputRequest>,
    pub delay_ms: u64,
}

impl RecordingSettled {
    pub fn returning(request: RuntimeInputRequest) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            request: Some(request),
            delay_ms: 0,
        }
    }

    pub fn with_delay(mut self, delay_ms: u64) -> Self {
        self.delay_ms = delay_ms;
        self
    }
}

#[async_trait]
impl SettledHandler for RecordingSettled {
    async fn on_settled(
        &self,
        event: &ExtensionEvent,
        _ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        lock(&self.seen).push(event.kind().as_str().to_string());
        Ok(self.request.clone())
    }
}

#[derive(Default)]
pub struct RecordingBusHandler {
    pub entries: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl BusHandler for RecordingBusHandler {
    async fn handle(
        &self,
        topic: &str,
        payload: &Value,
        _scope: Option<&ExecutionScope>,
        _ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        lock(&self.entries).push((topic.to_string(), payload.clone()));
        Ok(())
    }
}

pub struct DetachedProvider;

#[async_trait]
impl loom_runtime::SessionExtensionProvider for DetachedProvider {}

pub struct PendingProvider {
    pub requests: Mutex<Vec<ModelRequest>>,
}

impl PendingProvider {
    pub fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl ModelProvider for PendingProvider {
    fn name(&self) -> &str {
        "pending"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        lock(&self.requests).push(request);
        futures::stream::once(async {
            loom_core::ModelEvent::TextDelta {
                index: 0,
                delta: "partial".to_string(),
            }
        })
        .chain(futures::stream::pending())
        .boxed()
    }
}

pub struct HangingProvider {
    hang: AtomicBool,
    pub requests: Mutex<Vec<ModelRequest>>,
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
        lock(&self.requests).len()
    }
}

impl ModelProvider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        lock(&self.requests).push(request);
        if self.hang.load(Ordering::SeqCst) {
            futures::stream::once(async {
                loom_core::ModelEvent::TextDelta {
                    index: 0,
                    delta: "partial".to_string(),
                }
            })
            .chain(futures::stream::pending())
            .boxed()
        } else {
            futures::stream::once(async {
                loom_core::ModelEvent::Message(Message::assistant_text("completed"))
            })
            .boxed()
        }
    }
}

pub fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

pub fn write_locked_user_package(
    config_dir: &Path,
    workspace: &Path,
    state_dir_name: &str,
    package: &str,
) {
    let layout =
        loom_layout::WorkspaceLayout::new(workspace, state_dir_name).with_config_dir(config_dir);
    let package_dir = layout
        .user_packages_dir()
        .unwrap()
        .join(package)
        .join("1.0.0");
    write_file(
        &package_dir.join("manifest.toml"),
        &format!("name = \"{package}\"\nversion = \"1.0.0\"\nskills = [\"skills/{package}.md\"]\n"),
    );
    write_file(&package_dir.join("main.lua"), "-- package\n");
    write_file(
        &package_dir.join(format!("skills/{package}.md")),
        &format!("---\nname: {package}-skill\ndescription: package skill\n---\nPackage body.\n"),
    );
    let root = layout.user_packages_dir().unwrap();
    let lock_path = layout.user_packages_lockfile().unwrap();
    let relative = package_dir.strip_prefix(&root).unwrap();
    let digest = package_tree_digest(&package_dir).unwrap();
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut lockfile = Lockfile::load(&lock_path).unwrap();
    lockfile.upsert(LockedPackage {
        name: package.to_string(),
        version: "1.0.0".to_string(),
        source: format!("local:{}", package_dir.display()),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some(relative.to_string_lossy().replace('\\', "/")),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&lock_path).unwrap();
}

pub fn extension_resources_by_name(resources: &ResourceSet) -> Vec<String> {
    resources
        .skills
        .iter()
        .map(|skill| skill.name.clone())
        .collect()
}

pub fn event_kinds(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| {
            match event {
                AgentEvent::AgentEnd { .. } => "agent_end",
                AgentEvent::MessageEnd { .. } => "message_end",
                AgentEvent::AgentStart => "agent_start",
                _ => "other",
            }
            .to_string()
        })
        .collect()
}

pub fn assistant_message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

pub fn error_contains(error: &LoomError, needle: &str) -> bool {
    error.message.contains(needle)
}
