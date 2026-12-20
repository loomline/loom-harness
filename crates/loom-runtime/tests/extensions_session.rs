use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Hook, HookDecision, LoomError, Middleware, ModelProvider, ModelRequest, ModelStream,
    PromptSection, SystemPrompt, Tool, ToolCallContext, ToolContext, ToolOrigin, ToolResult,
};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, CommandContext, CommandHandler, CommandInfo, EntrySink,
    EventHandler, EventKind, ExecutionScope, ExtensionContext, ExtensionError, ExtensionEvent,
    ExtensionHost, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, ExtensionValue, Generation,
    HostCapabilities, NestedToolExecutor, RegisteredCommand, RegisteredSkill, RegisteredTemplate,
    STANDARD_CAPABILITIES, ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_layout::WorkspaceLayout;
use loom_resources::{
    DiscoveredResources, PromptTemplate, ResourceDiscoveryContext, ResourceDiscoveryHook,
    ResourceFilterSet, ResourceSet, ResourceSource, Skill, SkillContribution,
};
use loom_runtime::extensions::{ResourceMergeOptions, SessionExtensions, merge_resource_sets};
use loom_subagent::SubagentDefinition;
use serde_json::{Value, json};
use tempfile::tempdir;

fn capabilities() -> HostCapabilities {
    HostCapabilities::standard().with_capability("demo:register")
}

fn manifest(name: &str) -> loom_ext::ExtensionManifest {
    let requires = STANDARD_CAPABILITIES
        .iter()
        .copied()
        .chain(["demo:register"])
        .map(str::to_string)
        .collect();
    loom_ext::ExtensionManifest {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires,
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

fn scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("test-model".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    }
}

struct TestTool;

#[async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        "fake_tool"
    }

    fn description(&self) -> &str {
        "Tool registered by the fake extension"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("fake result")
    }
}

struct TestHook;

#[async_trait]
impl Hook for TestHook {
    async fn before_tool_call(
        &self,
        _call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        Ok(HookDecision::Continue)
    }
}

struct TestMiddleware;

#[async_trait]
impl Middleware for TestMiddleware {
    async fn system_prompt(
        &self,
        mut prompt: SystemPrompt,
        next: loom_core::SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        prompt
            .sections
            .push(PromptSection::new("fake", "Fake", "middleware"));
        next(prompt).await
    }
}

struct EchoCommand;

#[async_trait]
impl CommandHandler for EchoCommand {
    async fn execute(&self, args: &str, _ctx: &CommandContext) -> Result<String, LoomError> {
        Ok(format!("echo:{args}"))
    }
}

struct TestProvider;

impl ModelProvider for TestProvider {
    fn name(&self) -> &str {
        "fake-provider"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        futures::stream::empty().boxed()
    }
}

struct LoggingHandler {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl EventHandler for LoggingHandler {
    async fn handle(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "handler:{}:{}:g{}",
            event.kind(),
            ctx.extension_id(),
            ctx.generation()
        ));
        Ok(())
    }
}

fn build_snapshot(event_log: Arc<Mutex<Vec<String>>>) -> Arc<ExtensionSnapshot> {
    let host = ExtensionHost::new(capabilities());
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension("fake-ext", manifest("fake-ext"))
            .unwrap();
        api.register_tool(Arc::new(TestTool)).unwrap();
        api.register_hook(Arc::new(TestHook)).unwrap();
        api.register_middleware(Arc::new(TestMiddleware)).unwrap();
        api.register_command(RegisteredCommand::new(
            "echo",
            "Echo arguments",
            Arc::new(EchoCommand),
        ))
        .unwrap();
        api.register_provider(Arc::new(TestProvider)).unwrap();
        api.register_skill(RegisteredSkill::new(
            "ext-skill",
            "Extension skill",
            "Registered body.",
        ))
        .unwrap();
        api.register_skill(RegisteredSkill::new(
            "registered-override",
            "Registered override",
            "Registered override body.",
        ))
        .unwrap();
        api.register_template(RegisteredTemplate::new(
            "ext-tpl",
            "Extension template",
            "Template $1",
        ))
        .unwrap();
        api.register_extension_value(
            "demo:register",
            ExtensionValue::new("demo", "value-1", json!({"k": "v"})),
        )
        .unwrap();
        loom_subagent::register_subagent(
            &mut api,
            SubagentDefinition::named("worker").with_description("Worker from extension"),
        )
        .unwrap();
        api.on(
            EventKind::Custom,
            Arc::new(LoggingHandler { log: event_log }),
        )
        .unwrap();
    }
    builder.record_error(ExtensionError::for_extension("broken-ext", "setup failed"));
    Arc::new(builder.finish())
}

struct FakeScoped {
    tool: Arc<dyn Tool>,
    hook: Arc<dyn Hook>,
    middleware: Arc<dyn Middleware>,
}

impl ScopedExtensionRuntime for FakeScoped {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![self.tool.clone()]
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        vec![(self.tool.clone(), ToolOrigin::extension("fake"))]
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        vec![self.hook.clone()]
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![self.middleware.clone()]
    }
}

struct FakeHost {
    snapshot: Mutex<Arc<ExtensionSnapshot>>,
    capabilities: HostCapabilities,
    log: Arc<Mutex<Vec<String>>>,
    runtime_errors: Mutex<Vec<ExtensionHostError>>,
    changed: AtomicBool,
    reloads: AtomicU64,
    hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
}

impl FakeHost {
    fn new(
        capabilities: HostCapabilities,
        log: Arc<Mutex<Vec<String>>>,
        hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
        event_log: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        let snapshot = build_snapshot(event_log);
        Self {
            snapshot: Mutex::new(snapshot),
            capabilities,
            log,
            runtime_errors: Mutex::new(vec![ExtensionHostError {
                source: "fake-ext:callback".to_string(),
                message: "runtime warning".to_string(),
            }]),
            changed: AtomicBool::new(true),
            reloads: AtomicU64::new(1),
            hooks,
        }
    }

    fn log(&self, entry: impl Into<String>) {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(entry.into());
    }

    fn snapshot_handle(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn advance(&self, entry: &str) -> Arc<ExtensionSnapshot> {
        let generation = self.reloads.fetch_add(1, Ordering::SeqCst) + 1;
        let snapshot = Arc::new(ExtensionSnapshot::empty(Generation::new(generation)));
        *self
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.clone();
        self.log(entry);
        snapshot
    }

    fn scoped_view(&self) -> Arc<dyn ScopedExtensionRuntime> {
        Arc::new(FakeScoped {
            tool: Arc::new(TestTool),
            hook: Arc::new(TestHook),
            middleware: Arc::new(TestMiddleware),
        })
    }
}

#[async_trait]
impl ExtensionRuntimeHost for FakeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot_handle()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        vec![ExtensionHostInfo {
            id: "fake-ext".to_string(),
            name: "fake-ext".to_string(),
            version: "1.0.0".to_string(),
            source: "memory".to_string(),
            api_version: None,
            capabilities: vec!["tool:register".to_string()],
            errors: Vec::new(),
        }]
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        self.snapshot()
            .errors()
            .into_iter()
            .map(|error| ExtensionHostError {
                source: error
                    .extension_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "discovery".to_string()),
                message: error.message,
            })
            .collect()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        std::mem::take(
            &mut *self
                .runtime_errors
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    fn host_capabilities(&self) -> HostCapabilities {
        self.capabilities.clone()
    }

    fn set_session_scope(&self, session_id: String, scope: ExecutionScope) {
        self.log(format!("scope:{session_id}:{}", scope.agent_id));
    }

    fn clear_ephemeral(&self) {
        self.log("clear_ephemeral");
    }

    fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        self.log(format!("start:{reason:?}"));
        Ok(())
    }

    fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError> {
        self.log(format!("shutdown:{reason:?}"));
        Ok(())
    }

    fn reload_if_changed(&self) -> bool {
        self.log("reload_if_changed");
        self.changed.load(Ordering::SeqCst)
    }

    fn reload(&self) -> Arc<ExtensionSnapshot> {
        self.advance("reload")
    }

    fn reload_with_package_dirs(
        &self,
        package_dirs: Vec<PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        self.log(format!(
            "reload_packages:{}:{}",
            package_dirs.len(),
            u8::from(host_capabilities.is_some())
        ));
        self.advance("reload_rebuild")
    }

    fn scoped(&self, _scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped_view()
    }

    fn scoped_with_nested_executor(
        &self,
        _scope: ExecutionScope,
        _executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped_view()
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
        self.hooks.clone()
    }
}

struct NoopEntrySink;

impl EntrySink for NoopEntrySink {
    fn append_entry(&self, _namespace: &str, _data: Value) -> Result<String, LoomError> {
        Ok("entry-1".to_string())
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    session_id: String,
    scope_agent: String,
    workspace: PathBuf,
    state_dir: PathBuf,
    package_dirs: Vec<PathBuf>,
    extension_configs: BTreeMap<String, Value>,
    workspace_trusted: bool,
    has_model_catalog: bool,
    supports_tool_register: bool,
    has_entry_sink: bool,
}

struct FakeFactory {
    log: Arc<Mutex<Vec<String>>>,
    captured: Mutex<Vec<CapturedRequest>>,
    event_log: Arc<Mutex<Vec<String>>>,
    hooks: Vec<Arc<dyn ResourceDiscoveryHook>>,
}

impl FakeFactory {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            captured: Mutex::new(Vec::new()),
            event_log: Arc::new(Mutex::new(Vec::new())),
            hooks: Vec::new(),
        }
    }

    fn with_hooks(mut self, hooks: Vec<Arc<dyn ResourceDiscoveryHook>>) -> Self {
        self.hooks = hooks;
        self
    }

    fn log(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn event_log(&self) -> Vec<String> {
        self.event_log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn record(&self, request: &ExtensionHostRequest) {
        self.captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedRequest {
                session_id: request.session_id.clone(),
                scope_agent: request.scope.agent_id.clone(),
                workspace: request.layout.workspace_root().to_path_buf(),
                state_dir: request.layout.state_dir(),
                package_dirs: request.package_dirs.clone(),
                extension_configs: request.extension_configs.clone(),
                workspace_trusted: request.workspace_trusted,
                has_model_catalog: request.model_catalog.is_some(),
                supports_tool_register: request.host_capabilities.supports("tool:register"),
                has_entry_sink: request.entry_sink.is_some(),
            });
    }
}

impl ExtensionHostFactory for FakeFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push("create".to_string());
        self.record(&request);
        Ok(Arc::new(FakeHost::new(
            request.host_capabilities,
            self.log.clone(),
            self.hooks.clone(),
            self.event_log.clone(),
        )))
    }

    fn preview(
        &self,
        _request: &ExtensionHostRequest,
    ) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push("preview".to_string());
        Ok(Arc::new(ExtensionSnapshot::empty(Generation::new(7))))
    }
}

fn layout_in(dir: &tempfile::TempDir) -> WorkspaceLayout {
    WorkspaceLayout::new(dir.path().join("ws"), ".host-state")
        .with_config_dir(dir.path().join("config"))
}

fn request_for(layout: WorkspaceLayout) -> ExtensionHostRequest {
    ExtensionHostRequest::new(layout, scope("session-1", "session-1"), capabilities())
        .with_session_id("session-1")
        .with_package_dirs(vec![PathBuf::from("/packages/one")])
        .with_workspace_trusted(true)
        .with_extension_configs(BTreeMap::from([(
            "fake-ext".to_string(),
            json!({"enabled": true, "mode": "fast"}),
        )]))
        .with_model_catalog(json!([{"id": "test-model"}]))
        .with_entry_sink(Arc::new(NoopEntrySink))
}

#[tokio::test]
async fn session_loads_host_and_aggregates_all_extension_surfaces() {
    let dir = tempdir().unwrap();
    let layout = layout_in(&dir);
    let factory = Arc::new(FakeFactory::new());
    let request = request_for(layout.clone());
    let mut session = SessionExtensions::load(
        Some(factory.clone() as Arc<dyn ExtensionHostFactory>),
        request,
    )
    .unwrap();

    let captured = factory.captured();
    assert_eq!(captured.len(), 1);
    let captured = &captured[0];
    assert_eq!(captured.session_id, "session-1");
    assert_eq!(captured.scope_agent, "session-1");
    assert_eq!(captured.workspace, layout.workspace_root());
    assert_eq!(captured.state_dir, layout.state_dir());
    assert_eq!(captured.package_dirs, vec![PathBuf::from("/packages/one")]);
    assert_eq!(
        captured.extension_configs.get("fake-ext").unwrap()["mode"],
        "fast"
    );
    assert!(captured.workspace_trusted);
    assert!(captured.has_model_catalog);
    assert!(captured.supports_tool_register);
    assert!(captured.has_entry_sink);

    assert!(session.is_enabled());
    assert!(session.host().is_some());
    assert!(session.factory().is_some());
    assert_eq!(session.generation(), Some(1));
    assert_eq!(session.snapshot().unwrap().generation(), Generation::new(1));
    assert_eq!(session.package_dirs(), &[PathBuf::from("/packages/one")]);
    assert!(
        session
            .host_capabilities()
            .unwrap()
            .supports("demo:register")
    );

    let infos = session.extensions();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "fake-ext");
    let load_errors = session.load_errors();
    assert_eq!(load_errors.len(), 1);
    assert_eq!(load_errors[0].source, "broken-ext");
    assert_eq!(load_errors[0].message, "setup failed");
    let runtime_errors = session.take_runtime_errors();
    assert_eq!(runtime_errors.len(), 1);
    assert_eq!(runtime_errors[0].message, "runtime warning");
    assert!(session.take_runtime_errors().is_empty());

    let test_scope = scope("session-1", "session-1");
    let origins = session.tools_with_origins(&test_scope);
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0].0.name(), "fake_tool");
    assert_eq!(origins[0].1, ToolOrigin::extension("fake"));
    assert_eq!(session.tools(&test_scope).len(), 1);
    assert_eq!(session.hooks(&test_scope).len(), 1);
    assert_eq!(session.middlewares(&test_scope).len(), 1);
    assert_eq!(session.scoped(test_scope.clone()).tools().len(), 1);

    let commands = session.commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "echo");
    assert_eq!(commands[0].description, "Echo arguments");
    assert_eq!(
        session
            .run_command_scoped("echo", "hello", test_scope.clone())
            .await
            .unwrap(),
        Some("echo:hello".to_string())
    );
    assert_eq!(
        session
            .run_command_scoped("missing", "", test_scope.clone())
            .await
            .unwrap(),
        None
    );

    let providers = session.providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].0, "fake-provider");
    assert_eq!(session.skills().len(), 2);
    assert!(
        session
            .skills()
            .iter()
            .any(|skill| skill.name == "ext-skill")
    );
    let templates = session.templates();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].name, "ext-tpl");
    assert_eq!(session.extension_values().len(), 2);
    assert_eq!(session.extension_values_of_kind("demo").len(), 1);
    assert_eq!(session.extension_values_of_kind("subagent").len(), 1);
    assert_eq!(session.extension_values_of_kind("other").len(), 0);
    let subagents = session.subagent_definitions();
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0].name, "worker");
    assert_eq!(subagents[0].description, "Worker from extension");

    let event = ExtensionEvent::Custom {
        name: "ping".to_string(),
        payload: json!({"x": 1}),
    };
    session.dispatch_event(&event, None).await.unwrap();
    session
        .notify_event(&event, Some(&test_scope))
        .await
        .unwrap();
    let events = factory.event_log();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|entry| entry.contains("handler:custom")));

    session.session_start(SessionStartReason::Initial).unwrap();
    session
        .session_shutdown(SessionShutdownReason::Shutdown)
        .unwrap();
    session.clear_ephemeral();
    let new_scope = scope("session-2", "agent-2");
    session.set_session_scope("session-2", new_scope.clone());
    assert_eq!(session.request().session_id, "session-2");
    assert_eq!(session.request().scope.agent_id, "agent-2");
    let log = factory.log();
    assert!(log.contains(&"start:Initial".to_string()), "{log:?}");
    assert!(log.contains(&"shutdown:Shutdown".to_string()), "{log:?}");
    assert!(log.contains(&"clear_ephemeral".to_string()), "{log:?}");
    assert!(
        log.contains(&"scope:session-2:agent-2".to_string()),
        "{log:?}"
    );

    let preview =
        SessionExtensions::preview(factory.as_ref(), &request_for(layout.clone())).unwrap();
    assert_eq!(preview.generation(), Generation::new(7));
    assert!(factory.log().contains(&"preview".to_string()));
}

#[tokio::test]
async fn session_reload_tracks_package_dir_changes() {
    let dir = tempdir().unwrap();
    let factory = Arc::new(FakeFactory::new());
    let request = request_for(layout_in(&dir));
    let mut session = SessionExtensions::load(
        Some(factory.clone() as Arc<dyn ExtensionHostFactory>),
        request,
    )
    .unwrap();
    let initial_dirs = vec![PathBuf::from("/packages/one")];

    // Unchanged directories fall through to reload_if_changed.
    assert!(session.reload_with_package_dirs(initial_dirs.clone(), None));
    assert!(factory.log().contains(&"reload_if_changed".to_string()));
    assert_eq!(session.generation(), Some(1));

    // Changed directories rebuild through the host with the new dirs.
    let new_dirs = vec![
        PathBuf::from("/packages/one"),
        PathBuf::from("/packages/two"),
    ];
    assert!(session.reload_with_package_dirs(new_dirs.clone(), Some(HostCapabilities::standard())));
    assert_eq!(session.package_dirs(), new_dirs.as_slice());
    assert_eq!(session.request().package_dirs, new_dirs);
    assert_eq!(session.generation(), Some(2));
    let log = factory.log();
    assert!(log.contains(&"reload_packages:2:1".to_string()), "{log:?}");
    assert!(log.contains(&"reload_rebuild".to_string()), "{log:?}");

    // Original dirs change back and rebuild again; reload rebuilds regardless.
    let rebuilt = session.reload().unwrap();
    assert_eq!(rebuilt.generation(), Generation::new(3));
    assert_eq!(session.generation(), Some(3));
    assert!(session.reload_if_changed());
}

#[test]
fn session_merges_resources_synchronously_without_host() {
    let dir = tempdir().unwrap();
    let request = request_for(layout_in(&dir));
    let session = SessionExtensions::disabled(request);

    assert!(!session.is_enabled());
    assert!(session.host().is_none());
    assert_eq!(session.generation(), None);
    assert!(session.snapshot().is_none());
    assert!(session.extensions().is_empty());
    assert!(session.load_errors().is_empty());
    assert!(session.take_runtime_errors().is_empty());
    assert!(session.commands().is_empty());
    assert!(session.providers().is_empty());
    assert!(session.skills().is_empty());
    assert!(session.templates().is_empty());
    assert!(session.extension_values().is_empty());
    assert!(session.subagent_definitions().is_empty());
    assert!(session.resource_discovery_hooks().is_empty());
    assert!(session.host_capabilities().is_none());

    let test_scope = scope("session-1", "session-1");
    let scoped = session.scoped(test_scope.clone());
    assert!(scoped.tools().is_empty());
    assert!(scoped.tools_with_origins().is_empty());
    assert!(scoped.hooks().is_empty());
    assert!(scoped.middlewares().is_empty());
    assert!(session.tools_with_origins(&test_scope).is_empty());
    assert!(session.tools(&test_scope).is_empty());
    assert!(session.hooks(&test_scope).is_empty());
    assert!(session.middlewares(&test_scope).is_empty());

    let event = ExtensionEvent::Custom {
        name: "ping".to_string(),
        payload: json!({}),
    };
    futures::executor::block_on(async {
        assert_eq!(
            session
                .run_command_scoped("echo", "x", test_scope.clone())
                .await
                .unwrap(),
            None
        );
        session.dispatch_event(&event, None).await.unwrap();
        session
            .notify_event(&event, Some(&test_scope))
            .await
            .unwrap();
    });
    session.session_start(SessionStartReason::Initial).unwrap();
    session
        .session_shutdown(SessionShutdownReason::Shutdown)
        .unwrap();
    session.clear_ephemeral();
    assert!(!session.reload_if_changed());
    assert!(session.reload().is_none());

    let mut base = ResourceSet::default();
    base.skills.push(Skill {
        name: "base".to_string(),
        description: "Base".to_string(),
        body: "base body".to_string(),
        source: ResourceSource::Project,
        path: PathBuf::from("/base/SKILL.md"),
    });
    base.skills.push(Skill {
        name: "drop".to_string(),
        description: "Drop".to_string(),
        body: "drop body".to_string(),
        source: ResourceSource::Project,
        path: PathBuf::from("/drop/SKILL.md"),
    });
    let mut package = ResourceSet::default();
    package.skills.push(Skill {
        name: "pkg".to_string(),
        description: "Pkg".to_string(),
        body: "pkg body".to_string(),
        source: ResourceSource::Project,
        path: PathBuf::from("/pkg/SKILL.md"),
    });
    let filters = ResourceFilterSet::parse(vec!["!pkg"]).unwrap();
    let merged = session.merge_resources(
        ResourceMergeOptions::new(base)
            .with_package_resources(package)
            .with_filters(filters)
            .with_policy(|resources| {
                resources.skills.retain(|skill| skill.name != "drop");
            }),
    );
    assert!(merged.skill("base").is_some());
    assert!(merged.skill("pkg").is_none());
    assert!(merged.skill("drop").is_none());
}

struct RecordingDiscoveryHook {
    log: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Option<(ResourceDiscoveryContext, ResourceFilterSet)>>>,
}

#[async_trait]
impl ResourceDiscoveryHook for RecordingDiscoveryHook {
    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(format!("hook:{}", context.workspace.display()));
        *self.seen.lock().unwrap_or_else(|error| error.into_inner()) =
            Some((context.clone(), filter.clone()));
        Ok(DiscoveredResources {
            skills: vec![
                SkillContribution {
                    name: "hook-skill".to_string(),
                    description: "Hook skill".to_string(),
                    body: "from hook".to_string(),
                },
                SkillContribution {
                    name: "ext-skill".to_string(),
                    description: "Hook override".to_string(),
                    body: "hook body".to_string(),
                },
            ],
            templates: Vec::new(),
            themes: Vec::new(),
        })
    }
}

fn test_skill(name: &str, body: &str, source: ResourceSource) -> Skill {
    Skill {
        name: name.to_string(),
        description: format!("{name} description"),
        body: body.to_string(),
        source,
        path: PathBuf::from(format!("/{name}/SKILL.md")),
    }
}

#[tokio::test]
async fn session_merges_resources_with_hooks_filters_and_policy() {
    let dir = tempdir().unwrap();
    let hook_log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(None));
    let hook = Arc::new(RecordingDiscoveryHook {
        log: hook_log.clone(),
        seen: seen.clone(),
    });
    let factory = Arc::new(FakeFactory::new().with_hooks(vec![hook.clone()]));
    let request = request_for(layout_in(&dir));
    let session =
        SessionExtensions::load(Some(factory as Arc<dyn ExtensionHostFactory>), request).unwrap();
    assert_eq!(session.resource_discovery_hooks().len(), 1);

    let mut base = ResourceSet::default();
    base.skills
        .push(test_skill("shared", "base body", ResourceSource::Project));
    base.skills.push(test_skill(
        "base-only",
        "base only",
        ResourceSource::Project,
    ));
    base.skills.push(test_skill(
        "policy-drop",
        "drop me",
        ResourceSource::Project,
    ));
    base.templates.push(PromptTemplate {
        name: "base-tpl".to_string(),
        description: Some("Base template".to_string()),
        body: "base template".to_string(),
        source: ResourceSource::Project,
        path: PathBuf::from("/base-tpl.md"),
    });
    let mut package = ResourceSet::default();
    package.skills.push(test_skill(
        "shared",
        "package body",
        ResourceSource::Project,
    ));
    package
        .skills
        .push(test_skill("pkg-only", "pkg only", ResourceSource::Project));
    package.skills.push(test_skill(
        "registered-override",
        "package registered body",
        ResourceSource::Project,
    ));
    package.skills.push(test_skill(
        "ext-skill",
        "package ext body",
        ResourceSource::Project,
    ));
    package.templates.push(PromptTemplate {
        name: "base-tpl".to_string(),
        description: Some("Package template".to_string()),
        body: "package template".to_string(),
        source: ResourceSource::Project,
        path: PathBuf::from("/pkg-base-tpl.md"),
    });

    let filters = ResourceFilterSet::parse(vec!["!pkg-only", "!base-tpl"]).unwrap();
    let context = ResourceDiscoveryContext {
        workspace: layout_in(&dir).workspace_root().to_path_buf(),
        config_dir: dir.path().join("config"),
        project_trusted: true,
    };
    let options = ResourceMergeOptions::new(base)
        .with_package_resources(package)
        .with_discovery_context(context.clone())
        .with_filters(filters.clone())
        .with_policy(|resources| {
            resources.skills.retain(|skill| skill.name != "policy-drop");
        });
    let merged = session.merge_resources_async(options).await;

    assert_eq!(merged.skill("shared").unwrap().body, "package body");
    assert!(merged.skill("base-only").is_some());
    let registered = merged.skill("registered-override").unwrap();
    assert_eq!(registered.body, "Registered override body.");
    assert_eq!(registered.source, ResourceSource::Extension);
    assert_eq!(
        registered.path,
        PathBuf::from("extension:registered-override")
    );
    let ext = merged.skill("ext-skill").unwrap();
    assert_eq!(ext.body, "hook body");
    assert_eq!(ext.source, ResourceSource::Extension);
    assert_eq!(ext.path, PathBuf::from("<extension>"));
    assert_eq!(merged.skill("hook-skill").unwrap().body, "from hook");
    assert!(merged.skill("pkg-only").is_none());
    assert!(merged.skill("policy-drop").is_none());
    assert!(merged.template("base-tpl").is_none());
    let template = merged.template("ext-tpl").unwrap();
    assert_eq!(template.description.as_deref(), Some("Extension template"));
    assert!(merged.template("ext-tpl").is_some());

    let seen = seen.lock().unwrap().clone().expect("hook ran");
    assert_eq!(seen.0, context);
    assert_eq!(seen.1, filters);
    assert_eq!(hook_log.lock().unwrap().len(), 1);
}

#[test]
fn session_merge_resources_skips_hooks_without_discovery_context() {
    let dir = tempdir().unwrap();
    let hook_log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(None));
    let hook = Arc::new(RecordingDiscoveryHook {
        log: hook_log.clone(),
        seen,
    });
    let factory = Arc::new(FakeFactory::new().with_hooks(vec![hook]));
    let request = request_for(layout_in(&dir));
    let session =
        SessionExtensions::load(Some(factory as Arc<dyn ExtensionHostFactory>), request).unwrap();

    let mut base = ResourceSet::default();
    base.skills
        .push(test_skill("shared", "base body", ResourceSource::Project));
    let mut package = ResourceSet::default();
    package.skills.push(test_skill(
        "shared",
        "package body",
        ResourceSource::Project,
    ));
    let merged =
        session.merge_resources(ResourceMergeOptions::new(base).with_package_resources(package));
    assert_eq!(merged.skill("shared").unwrap().body, "package body");
    assert!(merged.skill("hook-skill").is_none());
    assert!(hook_log.lock().unwrap().is_empty());
}

#[test]
fn merge_resource_sets_overrides_by_name_and_sorts() {
    let mut target = ResourceSet::default();
    target
        .skills
        .push(test_skill("b", "target b", ResourceSource::User));
    target
        .skills
        .push(test_skill("a", "target a", ResourceSource::User));
    let mut source = ResourceSet::default();
    source
        .skills
        .push(test_skill("b", "source b", ResourceSource::Project));
    source
        .skills
        .push(test_skill("c", "source c", ResourceSource::Project));
    merge_resource_sets(&mut target, &source);
    let names: Vec<&str> = target
        .skills
        .iter()
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(names, vec!["a", "b", "c"]);
    assert_eq!(target.skill("a").unwrap().body, "target a");
    assert_eq!(target.skill("b").unwrap().body, "source b");
    assert_eq!(target.skill("b").unwrap().source, ResourceSource::Project);
}
