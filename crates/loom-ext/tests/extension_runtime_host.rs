mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{AgentInput, Hook, LoomError, Middleware, ModelProvider, Tool, ToolOrigin, Usage};
use loom_ext::extension_session::{ExtensionRuntime, ExtensionRuntimeSettings, ExtensionWakeInput};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, CommandInfo, ExecutionScope, ExtensionHostError,
    ExtensionHostFactory, ExtensionHostInfo, ExtensionHostRequest, ExtensionRuntimeHost,
    ExtensionSnapshot, Generation, HostCapabilities, InputDelivery, RuntimeInputRequest,
    ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_layout::WorkspaceLayout;
use loom_session::store::SessionStore;
use loom_testing::MemorySessionStore;
use serde_json::json;

use support::{MemorySink, manifest, recording_hook, recording_middleware, tool};

fn scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("fake-model".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    }
}

fn request() -> (ExtensionHostRequest, Arc<MemorySink>) {
    let layout = WorkspaceLayout::new("/tmp/ext-runtime-host", ".loom");
    let sink = MemorySink::new();
    let request = ExtensionHostRequest::new(
        layout,
        scope("session-1", "session-1"),
        HostCapabilities::standard().with_features(["scripting"]),
    )
    .with_session_id("session-1")
    .with_workspace_trusted(true)
    .with_package_dirs(vec![PathBuf::from("/tmp/packages/ext")])
    .with_extension_configs(BTreeMap::from([(
        "fake".to_string(),
        json!({"enabled": true, "prefix": "x"}),
    )]))
    .with_model_catalog(json!([{"id": "fake-model"}]))
    .with_entry_sink(sink.clone());
    (request, sink)
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    session_id: String,
    scope_agent: String,
    package_dirs: Vec<PathBuf>,
    extension_configs: BTreeMap<String, serde_json::Value>,
    workspace_trusted: bool,
    host_capabilities: HostCapabilities,
    has_model_catalog: bool,
    has_entry_sink: bool,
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
    reloads: AtomicU64,
    hook_log: Arc<Mutex<Vec<String>>>,
}

impl FakeHost {
    fn new(capabilities: HostCapabilities, log: Arc<Mutex<Vec<String>>>) -> Self {
        let snapshot = {
            let host = loom_ext::ExtensionHost::new(HostCapabilities::standard());
            let mut builder = host.begin_generation();
            drop(builder.begin_extension("fake", manifest("fake")).unwrap());
            builder.finish()
        };
        assert_eq!(snapshot.generation(), Generation::new(1));
        Self {
            snapshot: Mutex::new(Arc::new(snapshot)),
            capabilities,
            log,
            runtime_errors: Mutex::new(vec![ExtensionHostError {
                source: "fake:callback".to_string(),
                message: "runtime warning".to_string(),
            }]),
            reloads: AtomicU64::new(0),
            hook_log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn log(&self, entry: impl Into<String>) {
        self.log
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(entry.into());
    }

    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn advance(&self, entry: &str) -> Arc<ExtensionSnapshot> {
        let next = self.reloads.fetch_add(1, Ordering::SeqCst) + 2;
        let snapshot = Arc::new(ExtensionSnapshot::empty(Generation::new(next)));
        *self
            .snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = snapshot.clone();
        self.log(entry);
        snapshot
    }

    fn scoped_view(&self) -> Arc<dyn ScopedExtensionRuntime> {
        Arc::new(FakeScoped {
            tool: tool("fake_tool"),
            hook: recording_hook("fake_hook", &self.hook_log),
            middleware: recording_middleware("fake_middleware"),
        })
    }
}

#[async_trait]
impl ExtensionRuntimeHost for FakeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        vec![ExtensionHostInfo {
            id: "fake".to_string(),
            name: "fake".to_string(),
            version: "0.1.0".to_string(),
            source: "memory".to_string(),
            api_version: None,
            capabilities: vec!["tool:register".to_string()],
            errors: Vec::new(),
        }]
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        std::mem::take(&mut *self.runtime_errors.lock().unwrap())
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
        false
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
        _executor: Arc<dyn loom_ext::NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped_view()
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        vec![CommandInfo {
            name: "fake_command".to_string(),
            description: "Fake command".to_string(),
        }]
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        self.log(format!("command:{name}:{args}:{}", scope.agent_id));
        Ok(Some(format!("{name}:{args}")))
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn loom_resources::ResourceDiscoveryHook>> {
        Vec::new()
    }
}

struct FakeFactory {
    log: Arc<Mutex<Vec<String>>>,
    captured: Mutex<Vec<CapturedRequest>>,
}

impl FakeFactory {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            captured: Mutex::new(Vec::new()),
        }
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

    fn record(&self, request: &ExtensionHostRequest) {
        self.captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedRequest {
                session_id: request.session_id.clone(),
                scope_agent: request.scope.agent_id.clone(),
                package_dirs: request.package_dirs.clone(),
                extension_configs: request.extension_configs.clone(),
                workspace_trusted: request.workspace_trusted,
                host_capabilities: request.host_capabilities.clone(),
                has_model_catalog: request.model_catalog.is_some(),
                has_entry_sink: request.entry_sink.is_some(),
            });
    }
}

impl ExtensionHostFactory for FakeFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.record(&request);
        self.log
            .lock()
            .unwrap()
            .push(format!("create:{}", request.session_id));
        Ok(Arc::new(FakeHost::new(
            request.host_capabilities,
            self.log.clone(),
        )))
    }

    fn preview(&self, request: &ExtensionHostRequest) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        self.record(request);
        self.log.lock().unwrap().push("preview".to_string());
        Ok(Arc::new(ExtensionSnapshot::empty(Generation::new(0))))
    }
}

#[tokio::test]
async fn fake_host_factory_drives_generic_session_contract() {
    let factory = FakeFactory::new();
    let (request, _sink) = request();
    let preview = factory.preview(&request).unwrap();
    assert_eq!(preview.generation(), Generation::new(0));
    let host = factory.create(request.clone()).unwrap();

    let captures = factory.captured();
    assert_eq!(captures.len(), 2);
    for capture in &captures {
        assert_eq!(capture.session_id, "session-1");
        assert_eq!(capture.scope_agent, "session-1");
        assert_eq!(
            capture.package_dirs,
            vec![PathBuf::from("/tmp/packages/ext")]
        );
        assert_eq!(
            capture.extension_configs.get("fake"),
            Some(&json!({"enabled": true, "prefix": "x"}))
        );
        assert!(capture.workspace_trusted);
        assert_eq!(capture.host_capabilities, request.host_capabilities);
        assert!(capture.has_model_catalog);
        assert!(capture.has_entry_sink);
    }

    assert_eq!(host.generation(), 1);
    assert_eq!(host.extensions()[0].id, "fake");
    assert!(host.load_errors().is_empty());
    let errors = host.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].to_string(), "fake:callback: runtime warning");
    assert!(host.take_runtime_errors().is_empty());
    assert_eq!(host.commands()[0].name, "fake_command");

    let scoped = host.scoped(scope("session-1", "agent-1"));
    assert_eq!(scoped.tools()[0].name(), "fake_tool");
    assert_eq!(
        scoped.tools_with_origins()[0].1,
        ToolOrigin::extension("fake")
    );
    assert_eq!(scoped.hooks().len(), 1);
    assert_eq!(scoped.middlewares().len(), 1);

    let output = host
        .run_command_scoped("fake_command", "arg", scope("session-1", "agent-1"))
        .await
        .unwrap();
    assert_eq!(output.as_deref(), Some("fake_command:arg"));

    host.set_session_scope("session-2".to_string(), scope("session-2", "agent-2"));
    host.clear_ephemeral();
    host.session_start(SessionStartReason::Initial).unwrap();
    host.session_shutdown(SessionShutdownReason::Shutdown)
        .unwrap();
    assert!(!host.reload_if_changed());
    assert_eq!(host.reload().generation(), Generation::new(2));
    assert_eq!(
        host.reload_with_package_dirs(
            vec![PathBuf::from("/tmp/p2")],
            Some(HostCapabilities::standard()),
        )
        .generation(),
        Generation::new(3)
    );
    assert_eq!(host.generation(), 3);

    let log = factory.log();
    assert!(log.contains(&"preview".to_string()), "{log:?}");
    assert!(log.contains(&"create:session-1".to_string()), "{log:?}");
    assert!(
        log.contains(&"scope:session-2:agent-2".to_string()),
        "{log:?}"
    );
    assert!(log.contains(&"clear_ephemeral".to_string()), "{log:?}");
    assert!(
        log.iter().any(|entry| entry.starts_with("start:")),
        "{log:?}"
    );
    assert!(
        log.iter().any(|entry| entry.starts_with("shutdown:")),
        "{log:?}"
    );
    assert!(log.contains(&"reload_packages:1:1".to_string()), "{log:?}");
    assert!(
        log.contains(&"command:fake_command:arg:agent-1".to_string()),
        "{log:?}"
    );
}

#[tokio::test]
async fn fake_host_snapshot_wires_generic_session_runtime_queue_and_usage() {
    let factory = FakeFactory::new();
    let (request, sink) = request();
    let host = factory.create(request).unwrap();

    let store = Arc::new(MemorySessionStore::new());
    let session = store.create().unwrap();
    let session_id = Arc::new(Mutex::new(session.id.clone()));
    let runtime = ExtensionRuntime::new(
        store.clone(),
        session_id,
        ExtensionRuntimeSettings::default(),
    );
    runtime.set_snapshot(Some(host.snapshot()));
    runtime.set_root_scope(Some(scope(&session.id, &session.id)));

    let snapshot = runtime.snapshot().expect("snapshot set from host");
    assert_eq!(snapshot.generation(), Generation::new(1));

    let usage = Arc::new(Mutex::new(Vec::new()));
    let recorded = usage.clone();
    runtime.set_usage_observer(Some(Arc::new(move |usage: &Usage| {
        recorded.lock().unwrap().push(*usage);
    })));
    runtime.record_usage_observer(&Usage {
        input_tokens: 3,
        output_tokens: 4,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        budget_units: None,
    });
    assert_eq!(usage.lock().unwrap().len(), 1);

    let admitted = runtime.admit_request(
        "fake",
        Generation::new(1),
        RuntimeInputRequest::new(
            "fake:event",
            InputDelivery::StartIfIdle,
            "wake-1",
            AgentInput::text("from fake host"),
        ),
    );
    assert!(admitted.wake);
    let wakes = runtime.take_wake_inputs();
    assert_eq!(
        wakes,
        vec![ExtensionWakeInput {
            input: AgentInput::text("from fake host"),
            queue_only: false,
        }]
    );
    let stored = store.load(&session.id).unwrap();
    assert_eq!(stored.entries.len(), 1);
    let _ = sink;
}
