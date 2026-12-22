use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Hook, HookDecision, HookEvent,
    LoomError, Message, Middleware, ModelEvent, PromptSection, Role, StopReason, SystemPrompt,
    Tool, ToolCallContext, ToolContext, ToolOrigin, ToolResult,
};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, Generation, HostCapabilities,
    ScopedExtensionRuntime,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), source).unwrap();
}

fn tool_script(tool_name: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{tool_name}",
  description = "Workspace extension tool",
  schema = {{ type = "object", properties = {{}} }},
  execute = function() return "{tool_name}" end,
}}
"#
    )
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

struct InjectTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for InjectTool {
    fn name(&self) -> &str {
        "injected_tool"
    }

    fn description(&self) -> &str {
        "Tool supplied by a custom extension host"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text("injected result")
    }
}

struct InjectHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for InjectHook {
    async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("before:{}", call.tool_name));
        Ok(HookDecision::Continue)
    }

    async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("event".to_string());
        Ok(())
    }
}

struct InjectMiddleware {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Middleware for InjectMiddleware {
    async fn system_prompt(
        &self,
        mut prompt: SystemPrompt,
        next: loom_core::SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        self.log.lock().unwrap().push("system_prompt".to_string());
        prompt
            .sections
            .push(PromptSection::new("injected", "Injected", "marker"));
        next(prompt).await
    }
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
        vec![(self.tool.clone(), ToolOrigin::extension("fake_host"))]
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        vec![self.hook.clone()]
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![self.middleware.clone()]
    }
}

struct FakeHost {
    snapshot: Arc<ExtensionSnapshot>,
    tool_calls: Arc<AtomicUsize>,
    hook_log: Arc<Mutex<Vec<String>>>,
    middleware_log: Arc<Mutex<Vec<String>>>,
}

impl FakeHost {
    fn new(generation: u64) -> Self {
        Self {
            snapshot: Arc::new(ExtensionSnapshot::empty(Generation::new(generation))),
            tool_calls: Arc::new(AtomicUsize::new(0)),
            hook_log: Arc::new(Mutex::new(Vec::new())),
            middleware_log: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl ExtensionRuntimeHost for FakeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        vec![ExtensionHostInfo {
            id: "fake_host".to_string(),
            name: "fake_host".to_string(),
            version: "0.1.0".to_string(),
            source: "custom".to_string(),
            api_version: None,
            capabilities: vec!["tool:register".to_string()],
            errors: Vec::new(),
        }]
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn host_capabilities(&self) -> HostCapabilities {
        HostCapabilities::standard()
    }

    fn set_session_scope(&self, _session_id: String, _scope: ExecutionScope) {}

    fn clear_ephemeral(&self) {}

    fn session_start(&self, _reason: loom_ext::SessionStartReason) -> Result<(), LoomError> {
        Ok(())
    }

    fn session_shutdown(&self, _reason: loom_ext::SessionShutdownReason) -> Result<(), LoomError> {
        Ok(())
    }

    fn reload_if_changed(&self) -> bool {
        false
    }

    fn reload(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn reload_with_package_dirs(
        &self,
        _package_dirs: Vec<PathBuf>,
        _host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn scoped(&self, _scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        Arc::new(FakeScoped {
            tool: Arc::new(InjectTool {
                calls: self.tool_calls.clone(),
            }),
            hook: Arc::new(InjectHook {
                log: self.hook_log.clone(),
            }),
            middleware: Arc::new(InjectMiddleware {
                log: self.middleware_log.clone(),
            }),
        })
    }

    fn scoped_with_nested_executor(
        &self,
        scope: ExecutionScope,
        _executor: Arc<dyn loom_ext::NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped(scope)
    }

    fn providers(&self) -> Vec<(String, Arc<dyn loom_core::ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        vec![CommandInfo {
            name: "injected_command".to_string(),
            description: "Command supplied by a custom extension host".to_string(),
        }]
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        Ok(Some(format!("fake:{name}:{args}:{}", scope.session_id)))
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn loom_resources::ResourceDiscoveryHook>> {
        Vec::new()
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    session_id: String,
    extension_configs: BTreeMap<String, Value>,
    package_dirs: Vec<PathBuf>,
    has_entry_sink: bool,
    has_ui_broker: bool,
    has_input_sink: bool,
    has_model_job_sink: bool,
    has_nested_executor: bool,
    has_ui_descriptor_sink: bool,
    has_session_control_sink: bool,
    has_bus_sink: bool,
    has_cache_sink: bool,
}

struct FakeFactory {
    host: Arc<FakeHost>,
    requests: Mutex<Vec<CapturedRequest>>,
}

impl FakeFactory {
    fn new() -> Self {
        Self {
            host: Arc::new(FakeHost::new(7)),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl ExtensionHostFactory for FakeFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedRequest {
                session_id: request.session_id.clone(),
                extension_configs: request.extension_configs.clone(),
                package_dirs: request.package_dirs.clone(),
                has_entry_sink: request.entry_sink.is_some(),
                has_ui_broker: request.ui_broker.is_some(),
                has_input_sink: request.input_sink.is_some(),
                has_model_job_sink: request.model_job_sink.is_some(),
                has_nested_executor: request.nested_tool_executor.is_some(),
                has_ui_descriptor_sink: request.ui_descriptor_sink.is_some(),
                has_session_control_sink: request.session_control_sink.is_some(),
                has_bus_sink: request.bus_sink.is_some(),
                has_cache_sink: request.cache_sink.is_some(),
            });
        Ok(self.host.clone())
    }
}

#[tokio::test]
async fn custom_factory_exposes_tool_hook_middleware_and_command_in_session() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let mut config = test_config();
    config
        .extensions
        .insert("fake".to_string(), json!({"enabled": true}));
    let explicit_package = config_dir.join("packages/explicit/1.0.0");
    fs::create_dir_all(&explicit_package).unwrap();
    fs::write(
        explicit_package.join("manifest.toml"),
        "name = \"explicit\"\nversion = \"1.0.0\"\napi_version = \"1\"\nentry = \"main.lua\"\n",
    )
    .unwrap();
    fs::write(explicit_package.join("main.lua"), "-- explicit package").unwrap();
    let digest = loom_packages::package_tree_digest(&explicit_package).unwrap();
    let mut lockfile = loom_packages::Lockfile::default();
    lockfile.upsert(loom_packages::LockedPackage {
        name: "explicit".to_string(),
        version: "1.0.0".to_string(),
        source: "local:explicit".to_string(),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some("explicit/1.0.0".to_string()),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&config_dir.join("packages.lock")).unwrap();

    let factory = Arc::new(FakeFactory::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call-1", "injected_tool", json!({})),
        assistant_text("done"),
    ]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .with_extension_host_factory(factory.clone());
    let mut session =
        CodingSession::new_with_options(&workspace, config, provider.clone(), options).unwrap();

    assert!(session.services().extension_host_factory().is_some());
    assert!(tool_names(&session).contains(&"injected_tool".to_string()));
    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 7);
    assert!(
        infos
            .iter()
            .any(|info| info.name == "fake_host" && info.source.as_deref() == Some("custom")),
        "{infos:?}"
    );
    assert!(
        session
            .command_infos()
            .iter()
            .any(|command| command.name == "injected_command"),
        "{:?}",
        session.command_infos()
    );
    let output = session
        .run_command("injected_command", "arg")
        .await
        .unwrap();
    assert!(output.starts_with("fake:injected_command:arg:"), "{output}");

    let requests = factory.captured();
    assert!(!requests.is_empty());
    let captured = &requests[0];
    assert_eq!(captured.session_id, session.session_id());
    assert_eq!(
        captured.extension_configs.get("fake"),
        Some(&json!({"enabled": true}))
    );
    assert_eq!(
        captured.package_dirs,
        vec![explicit_package.clone()],
        "custom host must receive explicit package dirs only"
    );
    assert!(
        !captured
            .package_dirs
            .iter()
            .any(|dir| dir.starts_with(config_dir.join("bundled"))),
        "custom host received bundled goal package dirs: {:?}",
        captured.package_dirs
    );
    assert!(
        !config_dir.join("bundled").exists(),
        "custom host session must not materialize the bundled goal"
    );
    assert!(!tool_names(&session).contains(&"get_goal".to_string()));
    assert!(captured.has_entry_sink);
    assert!(captured.has_ui_broker);
    assert!(captured.has_input_sink);
    assert!(captured.has_model_job_sink);
    assert!(captured.has_nested_executor);
    assert!(captured.has_ui_descriptor_sink);
    assert!(captured.has_session_control_sink);
    assert!(captured.has_bus_sink);
    assert!(captured.has_cache_sink);

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            "hello",
            CancellationToken::new(),
            &mut |event: &AgentEvent| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::ToolExecutionEnd { tool_name, .. } if tool_name == "injected_tool")));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert!(
        first.tools.iter().any(|tool| tool.name == "injected_tool"),
        "{:?}",
        first.tools
    );
    let system = first.system.as_deref().unwrap_or_default();
    assert!(system.contains("Injected"), "{system}");
    assert!(system.contains("marker"), "{system}");
    assert!(!factory.host.middleware_log.lock().unwrap().is_empty());
    assert!(
        factory
            .host
            .hook_log
            .lock()
            .unwrap()
            .contains(&"before:injected_tool".to_string())
    );
    assert_eq!(factory.host.tool_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_extensions_skips_workspace_extensions_bundled_goal_and_completes_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(config_dir.join("extensions")).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    fs::write(
        config_dir.join("extensions/user.lua"),
        tool_script("user_tool"),
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("ok"),
        assistant_text("second"),
    ]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .without_extensions();
    let mut session =
        CodingSession::new_with_options(&workspace, config, provider.clone(), options).unwrap();

    assert!(session.services().extension_host_factory().is_none());
    assert!(
        session
            .services()
            .extension_host_factory_for(session.config())
            .is_none()
    );
    let names = tool_names(&session);
    assert!(!names.contains(&"workspace_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"user_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"get_goal".to_string()), "{names:?}");
    assert!(!names.contains(&"create_goal".to_string()), "{names:?}");
    assert!(!names.contains(&"update_goal".to_string()), "{names:?}");
    let (_, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "loom-goal"));
    assert!(!infos.iter().any(|info| info.name == "ws"));
    assert!(!config_dir.join("bundled").exists());
    assert!(!session.reload_extensions());
    assert!(
        !config_dir.join("bundled").exists(),
        "reload with extensions disabled must not materialize the bundled goal"
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "workspace_tool")
    );
    assert!(!requests[0].tools.iter().any(|tool| tool.name == "get_goal"));

    let names = tool_names(&session);
    assert!(!names.contains(&"workspace_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"get_goal".to_string()), "{names:?}");
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn default_host_loads_workspace_extensions_and_bundled_goal() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir);
    let mut session =
        CodingSession::new_with_options(&workspace, config, provider.clone(), options).unwrap();

    assert!(session.services().extension_host_factory().is_some());
    let names = tool_names(&session);
    for expected in ["workspace_tool", "get_goal", "create_goal", "update_goal"] {
        assert!(
            names.contains(&expected.to_string()),
            "missing {expected}: {names:?}"
        );
    }
    let (generation, infos) = session.extension_infos();
    assert!(generation > 0);
    assert!(
        infos.iter().any(|info| info.name == "loom-goal"),
        "{infos:?}"
    );
    let bundled = config_dir.join("bundled/loom-goal/0.1.0");
    assert!(bundled.join("manifest.toml").is_file());
    assert!(bundled.join("config.schema.json").is_file());
    assert_eq!(
        fs::read_to_string(bundled.join("main.lua")).unwrap(),
        include_str!("../../../extensions/loom-goal/main.lua")
    );

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(!provider.requests().is_empty());
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn host_wide_disabled_config_skips_workspace_user_and_bundled_extensions() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(config_dir.join("extensions")).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    fs::write(
        config_dir.join("extensions/user.lua"),
        tool_script("user_tool"),
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    config.extensions_enabled = Some(false);

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir);
    let mut session =
        CodingSession::new_with_options(&workspace, config, provider.clone(), options).unwrap();

    assert!(
        session
            .services()
            .extension_host_factory_for(session.config())
            .is_none()
    );
    let names = tool_names(&session);
    for hidden in [
        "workspace_tool",
        "user_tool",
        "get_goal",
        "create_goal",
        "update_goal",
    ] {
        assert!(
            !names.contains(&hidden.to_string()),
            "host-wide disable loaded `{hidden}`: {names:?}"
        );
    }
    let (_, infos) = session.extension_infos();
    for hidden in ["loom-goal", "ws", "user"] {
        assert!(
            !infos.iter().any(|info| info.name == hidden),
            "host-wide disable reported `{hidden}`: {infos:?}"
        );
    }
    assert!(!config_dir.join("bundled").exists());
    assert!(!session.reload_extensions());
    assert!(!config_dir.join("bundled").exists());

    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].tools.iter().any(|tool| tool.name == "get_goal"));
    assert!(
        !requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "workspace_tool")
    );
}

#[tokio::test]
async fn host_wide_disabled_config_skips_injected_custom_host() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let mut config = test_config();
    config.extensions_enabled = Some(false);

    let factory = Arc::new(FakeFactory::new());
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir)
        .with_extension_host_factory(factory.clone());
    let session = CodingSession::new_with_options(&workspace, config, provider, options).unwrap();

    assert!(factory.captured().is_empty());
    assert!(
        session
            .services()
            .extension_host_factory_for(session.config())
            .is_none()
    );
    let names = tool_names(&session);
    assert!(!names.contains(&"injected_tool".to_string()), "{names:?}");
    let (_, infos) = session.extension_infos();
    assert!(!infos.iter().any(|info| info.name == "fake_host"));
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|command| command.name == "injected_command")
    );
    assert!(!config_dir.join("bundled").exists());
}

#[cfg(not(feature = "scripting"))]
#[tokio::test]
async fn default_session_has_no_extension_host_without_scripting_feature() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    write_script(&workspace, "ws.lua", &tool_script("workspace_tool"));
    let mut config = test_config();
    config.trust_project = true;

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(&config_dir);
    let mut session =
        CodingSession::new_with_options(&workspace, config, provider.clone(), options).unwrap();

    assert!(session.services().extension_host_factory().is_none());
    let names = tool_names(&session);
    assert!(!names.contains(&"workspace_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"get_goal".to_string()), "{names:?}");
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
}
