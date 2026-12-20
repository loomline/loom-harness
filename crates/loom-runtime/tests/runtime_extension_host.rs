mod session_support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostUiBroker, ExtensionUiHandle as HostUiHandle,
    ExtensionUiRequest as HostUiRequest,
};
use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool, ToolOrigin};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, Generation, HostCapabilities,
    NestedToolExecutor, ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_protocol::results::CommandKind;
use loom_resources::ResourceDiscoveryHook;
use loom_runtime::{RuntimeConfig, RuntimeHooks, SessionOptions};
use loom_testing::ScriptedProvider;
use session_support::TestEnv;

#[derive(Clone, Debug)]
struct Captured {
    session_id: String,
    scope_session_id: String,
    workspace: PathBuf,
    state_dir: PathBuf,
    config_dir: Option<PathBuf>,
    workspace_trusted: bool,
    extension_configs: Vec<String>,
    has_model_catalog: bool,
    has_entry_sink: bool,
    has_ui_broker: bool,
    has_ui_descriptor_sink: bool,
    has_input_sink: bool,
    has_model_job_sink: bool,
    has_nested_tool_executor: bool,
    has_session_control_sink: bool,
    tool_register_supported: bool,
}

struct EmptyScoped;

impl ScopedExtensionRuntime for EmptyScoped {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        Vec::new()
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        Vec::new()
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        Vec::new()
    }
}

struct FakeHost {
    snapshot: Arc<ExtensionSnapshot>,
    scopes: Mutex<Vec<String>>,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            snapshot: Arc::new(ExtensionSnapshot::empty(Generation::new(4))),
            scopes: Mutex::new(Vec::new()),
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
            id: "fake".to_string(),
            name: "fake-ext".to_string(),
            version: "1.2.0".to_string(),
            source: "fake.lua".to_string(),
            api_version: Some("1".to_string()),
            capabilities: vec!["command:register".to_string()],
            errors: Vec::new(),
        }]
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        vec![ExtensionHostError {
            source: "fake.lua".to_string(),
            message: "load warning".to_string(),
        }]
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        vec![ExtensionHostError {
            source: "fake.lua".to_string(),
            message: "runtime warning".to_string(),
        }]
    }

    fn host_capabilities(&self) -> HostCapabilities {
        HostCapabilities::standard()
    }

    fn set_session_scope(&self, session_id: String, scope: ExecutionScope) {
        self.scopes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(format!("{session_id}:{}", scope.agent_id));
    }

    fn clear_ephemeral(&self) {}

    fn session_start(&self, _reason: SessionStartReason) -> Result<(), LoomError> {
        Ok(())
    }

    fn session_shutdown(&self, _reason: SessionShutdownReason) -> Result<(), LoomError> {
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
        Arc::new(EmptyScoped)
    }

    fn scoped_with_nested_executor(
        &self,
        _scope: ExecutionScope,
        _executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        Arc::new(EmptyScoped)
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        vec![CommandInfo {
            name: "fake-cmd".to_string(),
            description: "fake command".to_string(),
        }]
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        _scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        if name == "fake-cmd" {
            Ok(Some(format!("fake:{args}")))
        } else {
            Ok(None)
        }
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        Vec::new()
    }
}

struct TestFactory {
    captured: Mutex<Vec<Captured>>,
}

impl ExtensionHostFactory for TestFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(Captured {
                session_id: request.session_id.clone(),
                scope_session_id: request.scope.session_id.clone(),
                workspace: request.layout.workspace_root().to_path_buf(),
                state_dir: request.layout.state_dir(),
                config_dir: request.layout.config_dir().map(PathBuf::from),
                workspace_trusted: request.workspace_trusted,
                extension_configs: request.extension_configs.keys().cloned().collect(),
                has_model_catalog: request.model_catalog.is_some(),
                has_entry_sink: request.entry_sink.is_some(),
                has_ui_broker: request.ui_broker.is_some(),
                has_ui_descriptor_sink: request.ui_descriptor_sink.is_some(),
                has_input_sink: request.input_sink.is_some(),
                has_model_job_sink: request.model_job_sink.is_some(),
                has_nested_tool_executor: request.nested_tool_executor.is_some(),
                has_session_control_sink: request.session_control_sink.is_some(),
                tool_register_supported: request.host_capabilities.supports("tool:register"),
            });
        Ok(Arc::new(FakeHost::new()))
    }
}

struct RecordingHostBroker {
    session_id: Mutex<Option<String>>,
}

#[async_trait]
impl HostUiBroker for RecordingHostBroker {
    async fn show(&self, request: HostUiRequest) -> Result<HostUiHandle, LoomError> {
        *self
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(request.session_id.clone());
        Ok(HostUiHandle {
            request_id: "ui-1".to_string(),
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _handle: &HostUiHandle,
        _document: loom_protocol::ui::UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &HostUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(
        &self,
        _handle: &HostUiHandle,
    ) -> Result<loom_protocol::ui::ExtensionUiResponse, LoomError> {
        Ok(loom_protocol::ui::ExtensionUiResponse {
            action: loom_protocol::ui::ExtensionUiAction::Submitted,
            values: std::collections::BTreeMap::new(),
        })
    }
}

fn config_with_extensions() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project: true,
        extensions: std::collections::BTreeMap::from([(
            "fake-ext".to_string(),
            serde_json::json!({"enabled": true, "mode": "fast"}),
        )]),
        ..RuntimeConfig::default()
    }
}

#[tokio::test]
async fn session_loads_injected_extension_host_with_generic_sinks() {
    let env = TestEnv::new();
    let factory = Arc::new(TestFactory {
        captured: Mutex::new(Vec::new()),
    });
    let config = config_with_extensions();
    let resolved = env.resolved(&config, "embed-model");
    let options = SessionOptions::new()
        .with_session_store(env.store.clone())
        .with_blob_store(env.blob.clone())
        .with_api_key_store(env.api_keys.clone())
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_factory(factory.clone());
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        RuntimeHooks::default(),
    )
    .expect("session with injected extension host");

    let captured = factory.captured.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    let captured = &captured[0];
    assert_eq!(captured.session_id, "session-1");
    assert_eq!(captured.scope_session_id, "session-1");
    assert_eq!(captured.workspace, env.workspace);
    assert_eq!(captured.state_dir, env.workspace.join(".host-state"));
    assert_eq!(
        captured.config_dir.as_deref(),
        Some(env.config_dir.as_path())
    );
    assert!(captured.workspace_trusted);
    assert_eq!(captured.extension_configs, vec!["fake-ext".to_string()]);
    assert!(captured.has_model_catalog);
    assert!(captured.has_entry_sink);
    assert!(captured.has_ui_broker);
    assert!(captured.has_ui_descriptor_sink);
    assert!(captured.has_input_sink);
    assert!(captured.has_model_job_sink);
    assert!(captured.has_nested_tool_executor);
    assert!(captured.has_session_control_sink);
    assert!(captured.tool_register_supported);

    assert!(session.extension_host().is_some());
    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 4);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "fake-ext");
    let commands = session.protocol_command_infos();
    let command = commands
        .iter()
        .find(|command| command.name == "fake-cmd")
        .expect("extension command");
    assert_eq!(command.kind, CommandKind::Extension);

    assert_eq!(
        session.run_command("fake-cmd", "hi").await.unwrap(),
        "fake:hi"
    );
    let errors = session.take_extension_errors();
    assert!(errors.iter().any(|error| error.contains("load warning")));
    assert!(errors.iter().any(|error| error.contains("runtime warning")));
}

#[tokio::test]
async fn extension_ui_adapter_fails_closed_until_broker_is_installed() {
    let env = TestEnv::new();
    let factory = Arc::new(TestFactory {
        captured: Mutex::new(Vec::new()),
    });
    let config = config_with_extensions();
    let resolved = env.resolved(&config, "embed-model");
    let options = env
        .options()
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_factory(factory);
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        RuntimeHooks::default(),
    )
    .unwrap();

    let request = loom_ext::ExtensionUiRequest {
        extension: "fake-ext".to_string(),
        generation: 4,
        document: loom_ext::UiDocument {
            title: Some("Hello".to_string()),
            body: Vec::new(),
        },
    };
    let broker = loom_runtime::SessionExtensionUiBroker::new(
        session.extension_ui_slot(),
        Arc::new(Mutex::new(session.session_id().to_string())),
    );
    let error = loom_ext::ExtensionUiBroker::show(&broker, request.clone())
        .await
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Config);

    let recording = Arc::new(RecordingHostBroker {
        session_id: Mutex::new(None),
    });
    session.set_extension_ui_broker(Some(recording.clone()));
    let handle = loom_ext::ExtensionUiBroker::show(&broker, request)
        .await
        .expect("broker installed");
    assert_eq!(handle.request_id, "ui-1");
    assert_eq!(
        recording
            .session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref(),
        Some("session-1")
    );
    let response = loom_ext::ExtensionUiBroker::wait(&broker, &handle)
        .await
        .unwrap();
    assert_eq!(response.action, loom_ext::ExtensionUiAction::Submitted);
}
