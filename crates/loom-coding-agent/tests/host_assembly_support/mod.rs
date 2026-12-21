use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_coding_agent::config::{self, Config, ModelOverride};
use loom_coding_agent::host::CodingHostSession;
use loom_coding_agent::session::SessionOptions;
use loom_core::{
    ContentBlock, LoomError, Message, ModelEvent, ModelProvider, PermissionMode, PermissionRequest,
    Role, ToolAnnotations, ToolOrigin,
};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, Generation, HostCapabilities,
    ScopedExtensionRuntime,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::TempDir;

pub struct Fixture {
    pub dir: TempDir,
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub store: Arc<MemorySessionStore>,
    pub blob: Arc<MemoryBlobStore>,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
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

    pub fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .with_blob_store(self.blob.clone())
            .with_config_dir(&self.config_dir)
    }

    pub fn resolved(&self, config: &Config) -> config::ResolvedModel {
        let catalog = config::build_catalog(config);
        config::resolve_model_with_env(config, &catalog, &|_| None).unwrap()
    }
}

pub fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Default::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(32_000),
            max_output_tokens: Some(4_000),
            ..Default::default()
        },
    );
    config
}

pub fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

pub fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

pub fn tool_results(session: &CodingHostSession) -> Vec<(String, bool, String)> {
    session
        .project()
        .unwrap()
        .into_iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let text = content
                    .into_iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some((tool_call_id, is_error, text))
            }
            _ => None,
        })
        .collect()
}

pub fn request(
    tool_name: &str,
    arguments: serde_json::Value,
    is_read_only: bool,
    annotations: ToolAnnotations,
) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool_name,
        arguments,
        PermissionMode::new("default"),
        is_read_only,
    )
    .with_annotations(annotations)
}

#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub session_id: String,
    pub extension_configs: BTreeMap<String, serde_json::Value>,
    pub package_dirs: Vec<PathBuf>,
    pub capabilities: HostCapabilities,
    pub has_entry_sink: bool,
    pub has_ui_broker: bool,
    pub has_input_sink: bool,
    pub has_model_job_sink: bool,
    pub has_nested_executor: bool,
    pub has_ui_descriptor_sink: bool,
    pub has_session_control_sink: bool,
    pub has_bus_sink: bool,
    pub has_cache_sink: bool,
}

struct EmptyScoped;

impl ScopedExtensionRuntime for EmptyScoped {
    fn tools(&self) -> Vec<Arc<dyn loom_core::Tool>> {
        Vec::new()
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn loom_core::Tool>, ToolOrigin)> {
        Vec::new()
    }

    fn hooks(&self) -> Vec<Arc<dyn loom_core::Hook>> {
        Vec::new()
    }

    fn middlewares(&self) -> Vec<Arc<dyn loom_core::Middleware>> {
        Vec::new()
    }
}

struct RecordingHost {
    snapshot: Arc<ExtensionSnapshot>,
}

#[async_trait::async_trait]
impl ExtensionRuntimeHost for RecordingHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        Vec::new()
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
        Arc::new(EmptyScoped)
    }

    fn scoped_with_nested_executor(
        &self,
        _scope: ExecutionScope,
        _executor: Arc<dyn loom_ext::NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        Arc::new(EmptyScoped)
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        Vec::new()
    }

    async fn run_command_scoped(
        &self,
        _name: &str,
        _args: &str,
        _scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        Ok(None)
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn loom_resources::ResourceDiscoveryHook>> {
        Vec::new()
    }
}

pub struct RecordingFactory {
    requests: Mutex<Vec<CapturedRequest>>,
}

impl RecordingFactory {
    pub fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn captured(&self) -> Vec<CapturedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl ExtensionHostFactory for RecordingFactory {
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
                capabilities: request.host_capabilities.clone(),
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
        Ok(Arc::new(RecordingHost {
            snapshot: Arc::new(ExtensionSnapshot::empty(Generation::new(7))),
        }))
    }
}
