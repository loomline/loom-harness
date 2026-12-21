mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, ContentBlock, Hook, LoomError, Middleware, ModelEvent, ModelProvider, Tool,
    ToolOrigin,
};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, Generation, HostCapabilities,
    NestedToolExecutor, ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_resources::ResourceDiscoveryHook;
use loom_runtime::{RuntimeConfig, RuntimeHooks, SessionOptions};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use support::{
    CountingMiddleware, HostEnv, HostPromptHook, HostTool, STATE_DIR_NAME, execution_scope,
    host_config, write_host_package,
};

struct FakeScoped {
    middleware_calls: Arc<AtomicUsize>,
}

impl ScopedExtensionRuntime for FakeScoped {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(HostTool::new("ext-tool", "ext-tool:ok"))]
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        vec![(
            Arc::new(HostTool::new("ext-tool", "ext-tool:ok")),
            ToolOrigin::Extension("fake-ext".to_string()),
        )]
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        vec![Arc::new(HostPromptHook)]
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(CountingMiddleware {
            calls: self.middleware_calls.clone(),
        })]
    }
}

struct FakeHost {
    snapshot: Arc<ExtensionSnapshot>,
    middleware_calls: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

impl FakeHost {
    fn new(middleware_calls: Arc<AtomicUsize>) -> Self {
        Self {
            snapshot: Arc::new(ExtensionSnapshot::empty(Generation::new(7))),
            middleware_calls,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ExtensionRuntimeHost for FakeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.snapshot.clone()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        vec![ExtensionHostInfo {
            id: "fake-ext".to_string(),
            name: "fake-ext".to_string(),
            version: "1.0.0".to_string(),
            source: "fake".to_string(),
            api_version: Some("1".to_string()),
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
        Arc::new(FakeScoped {
            middleware_calls: self.middleware_calls.clone(),
        })
    }

    fn scoped_with_nested_executor(
        &self,
        _scope: ExecutionScope,
        _executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped(_scope)
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        vec![CommandInfo {
            name: "ext-cmd".to_string(),
            description: "fake extension command".to_string(),
        }]
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        _scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        if name == "ext-cmd" {
            Ok(Some(format!("ext:{args}")))
        } else {
            Ok(None)
        }
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        Vec::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct CapturedRequest {
    workspace_root: PathBuf,
    state_dir: PathBuf,
    state_dir_name: String,
    config_dir: Option<PathBuf>,
    session_id: String,
    extension_configs: BTreeMap<String, Value>,
    package_dirs: Vec<PathBuf>,
    workspace_trusted: bool,
    host_capabilities: HostCapabilities,
    has_entry_sink: bool,
    has_ui_broker: bool,
    has_ui_descriptor_sink: bool,
    has_input_sink: bool,
    has_model_job_sink: bool,
    has_nested_tool_executor: bool,
    has_session_control_sink: bool,
    has_bus_sink: bool,
    has_cache_sink: bool,
}

impl CapturedRequest {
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
            has_ui_broker: request.ui_broker.is_some(),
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

struct FakeFactory {
    host: Arc<FakeHost>,
    created: Arc<AtomicUsize>,
    requests: Mutex<Vec<CapturedRequest>>,
}

impl FakeFactory {
    fn new(host: Arc<FakeHost>) -> Self {
        Self {
            host,
            created: Arc::new(AtomicUsize::new(0)),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<CapturedRequest> {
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
        self.created.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedRequest::from_request(&request));
        Ok(self.host.clone() as Arc<dyn ExtensionRuntimeHost>)
    }
}

#[tokio::test]
async fn injected_extension_host_supplies_tool_hook_middleware_and_command() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant(vec![
            ContentBlock::tool_call("call-ext", "ext-tool", json!({})),
        ]))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "done",
        ))],
    ]));
    let middleware_calls = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(FakeHost::new(middleware_calls.clone()));
    let factory = Arc::new(FakeFactory::new(host.clone()));
    let extra_package = write_host_package(&env.dir.path().join("extra-pkg"), "host-pkg");
    let mut config = host_config("host-model", Some("bypass"));
    config.trust_project = true;
    config.extensions.insert(
        "fake-ext".to_string(),
        json!({"enabled": true, "mode": "fast"}),
    );
    let options = env.options().with_extension_host_factory(factory.clone());
    let hooks = RuntimeHooks::new().with_package_dir(extra_package.clone());
    let mut session = env.start(
        config.clone(),
        "host-model",
        Some(provider.clone()),
        options,
        hooks,
    );

    assert_eq!(factory.created.load(Ordering::SeqCst), 1);
    assert!(session.extension_host().is_some());
    assert!(
        session.resources().skill("host-pkg-skill").is_some(),
        "extra package resources must merge into the session"
    );
    let requests = factory.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.workspace_root, env.workspace);
    assert_eq!(request.state_dir, env.workspace.join(STATE_DIR_NAME));
    assert_eq!(request.state_dir_name, STATE_DIR_NAME);
    assert_eq!(
        request.config_dir.as_deref(),
        Some(env.config_dir.as_path())
    );
    assert_eq!(request.session_id, session.session_id());
    assert_eq!(request.extension_configs, config.extensions);
    assert_eq!(request.package_dirs, vec![extra_package]);
    assert!(request.workspace_trusted);
    assert!(request.host_capabilities.supports("tool:register"));
    assert!(request.host_capabilities.supports("mode:bypass"));
    assert!(request.has_entry_sink);
    assert!(request.has_ui_broker);
    assert!(request.has_ui_descriptor_sink);
    assert!(request.has_input_sink);
    assert!(request.has_model_job_sink);
    assert!(request.has_nested_tool_executor);
    assert!(request.has_session_control_sink);
    assert!(request.has_bus_sink);
    assert!(request.has_cache_sink);

    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 7);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "fake-ext");
    assert_eq!(infos[0].version, "1.0.0");
    assert_eq!(
        session.tool_origins().get("ext-tool"),
        Some(&ToolOrigin::Extension("fake-ext".to_string()))
    );
    assert!(
        session
            .command_infos()
            .iter()
            .any(|command| command.name == "ext-cmd")
    );
    assert_eq!(
        session.run_command("ext-cmd", "hello").await.unwrap(),
        "ext:hello"
    );
    assert!(session.take_extension_errors().is_empty());

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            "use extension tool",
            loom_core::CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        loom_core::AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error: false,
            ..
        } if tool_name == "ext-tool"
            && result.content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "ext-tool:ok"))
    )));
    assert_eq!(middleware_calls.load(Ordering::SeqCst), 2);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("secondary host hook prompt"), "{system}");
    assert!(session.project().unwrap().iter().any(|message| {
        message.content.iter().any(|block| matches!(
            block,
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: false,
                content,
                ..
            } if tool_call_id == "call-ext"
                && content.iter().any(|inner| matches!(inner, ContentBlock::Text { text } if text == "ext-tool:ok"))
        ))
    }));
}

enum DisabledCase {
    NoFactory,
    WithoutExtensions,
    ConfigDisabled,
    ConfigMapDisabled,
}

#[tokio::test]
async fn scripted_tool_turn_completes_without_extension_host() {
    for case in [
        DisabledCase::NoFactory,
        DisabledCase::WithoutExtensions,
        DisabledCase::ConfigDisabled,
        DisabledCase::ConfigMapDisabled,
    ] {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(loom_core::Message::assistant(vec![
                ContentBlock::tool_call("call-host", "host-tool", json!({})),
            ]))],
            vec![ModelEvent::Message(loom_core::Message::assistant_text(
                "done",
            ))],
        ]));
        let middleware_calls = Arc::new(AtomicUsize::new(0));
        let host = Arc::new(FakeHost::new(middleware_calls));
        let factory = Arc::new(FakeFactory::new(host.clone()));
        let mut config: RuntimeConfig = host_config("host-model", Some("bypass"));
        let options: SessionOptions = match case {
            DisabledCase::NoFactory => env.options(),
            DisabledCase::WithoutExtensions => env
                .options()
                .with_extension_host_factory(factory.clone())
                .without_extensions(),
            DisabledCase::ConfigDisabled => {
                config.extensions_enabled = Some(false);
                env.options().with_extension_host_factory(factory.clone())
            }
            DisabledCase::ConfigMapDisabled => {
                config
                    .extensions
                    .insert("enabled".to_string(), json!(false));
                env.options().with_extension_host_factory(factory.clone())
            }
        };
        let hooks =
            RuntimeHooks::new().with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
        let mut session = env.start(config, "host-model", Some(provider), options, hooks);

        assert_eq!(factory.created.load(Ordering::SeqCst), 0);
        assert!(factory.requests().is_empty());
        assert_eq!(host.calls(), 0);
        assert!(session.extension_host().is_none());
        assert_eq!(session.extension_infos(), (0, Vec::new()));
        assert!(session.extension_commands().is_empty());
        assert!(
            !session
                .command_infos()
                .iter()
                .any(|command| command.name == "ext-cmd")
        );

        let mut events = Vec::new();
        let reason = session
            .run_turn(
                "run host tool",
                loom_core::CancellationToken::new(),
                &mut |event| events.push(event.clone()),
            )
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert!(events.iter().any(|event| matches!(
            event,
            loom_core::AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error: false,
                ..
            } if tool_name == "host-tool"
                && result.content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "host-tool:ok"))
        )));
    }
}

#[tokio::test]
async fn preloaded_host_is_first_class_disabled_safely_and_conflicts_with_factory() {
    let env = HostEnv::new();
    let host = Arc::new(FakeHost::new(Arc::new(AtomicUsize::new(0))));
    let scope = execution_scope("placeholder", "placeholder");

    let hooks = RuntimeHooks::new()
        .with_extension_host(host.clone(), scope.clone())
        .with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider),
        env.options(),
        hooks,
    );
    assert!(session.extension_host().is_some());
    let names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(names.iter().any(|name| name == "ext-tool"), "{names:?}");
    assert!(
        session
            .extension_infos()
            .1
            .iter()
            .any(|info| info.name == "fake-ext")
    );
    assert!(host.calls() > 0);
    session.shutdown();

    for options in [
        env.options().without_extensions(),
        env.options().with_extension_host(None),
    ] {
        let disabled_host = Arc::new(FakeHost::new(Arc::new(AtomicUsize::new(0))));
        let hooks = RuntimeHooks::new()
            .with_extension_host(disabled_host.clone(), scope.clone())
            .with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
        let mut session = env.start(
            host_config("host-model", Some("bypass")),
            "host-model",
            Some(Arc::new(ScriptedProvider::new(vec![vec![
                ModelEvent::Message(loom_core::Message::assistant_text("ok")),
            ]]))),
            options,
            hooks,
        );
        assert!(session.extension_host().is_none());
        assert_eq!(
            disabled_host.calls(),
            0,
            "disabled preloaded host got calls"
        );
        let names: Vec<String> = session
            .tools()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert!(!names.iter().any(|name| name == "ext-tool"), "{names:?}");
        assert!(session.extension_infos().1.is_empty());
        let reason = session
            .run_turn(
                "run host tool",
                loom_core::CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
    }

    let conflict_host = Arc::new(FakeHost::new(Arc::new(AtomicUsize::new(0))));
    let factory = Arc::new(FakeFactory::new(conflict_host.clone()));
    let hooks = RuntimeHooks::new().with_extension_host(conflict_host.clone(), scope);
    let config = host_config("host-model", Some("bypass"));
    let resolved = env.resolved(&config, "host-model");
    let error = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options().with_extension_host_factory(factory.clone()),
        hooks,
    )
    .err()
    .expect("factory plus preloaded host must fail");
    assert!(error.message.contains("extension host conflict"), "{error}");
    assert_eq!(factory.created.load(Ordering::SeqCst), 0);
    assert_eq!(conflict_host.calls(), 0);
}
