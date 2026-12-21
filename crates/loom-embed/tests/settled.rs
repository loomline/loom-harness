//! Settled dispatch and extension control draining for directly built sessions.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, Hook, LoomError, Message, Middleware, ModelEvent, ModelProvider, Tool,
    ToolOrigin,
};
use loom_embed::{
    EmbeddingBuilder, MemoryApiKeyStore, ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig,
};
use loom_ext::{
    CommandInfo, EVENT_SUBSCRIBE, ExecutionScope, ExtensionContext, ExtensionEvent, ExtensionHost,
    ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo, ExtensionHostRequest,
    ExtensionManifest, ExtensionRuntimeHost, ExtensionSnapshot, HostCapabilities,
    NestedToolExecutor, RuntimeInputRequest, SESSION_CONTROL, ScopedExtensionRuntime,
    SessionShutdownReason, SessionStartReason, SettledHandler,
};
use loom_resources::ResourceDiscoveryHook;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

const STATE_DIR_NAME: &str = ".embed-state";

#[derive(Debug, Clone, PartialEq)]
struct SettledRecord {
    trigger: Option<String>,
    reason: Option<AgentEndReason>,
    error: Option<LoomError>,
}

struct RecordingSettled {
    records: Arc<Mutex<Vec<SettledRecord>>>,
}

#[async_trait]
impl SettledHandler for RecordingSettled {
    async fn on_settled(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        if let ExtensionEvent::AgentSettled {
            scope,
            reason,
            error,
            ..
        } = event
        {
            self.records
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(SettledRecord {
                    trigger: scope.trigger.clone(),
                    reason: reason.clone(),
                    error: error.clone(),
                });
        }
        ctx.shutdown()?;
        Ok(None)
    }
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

struct StaticRuntimeHost {
    host: ExtensionHost,
}

#[async_trait]
impl ExtensionRuntimeHost for StaticRuntimeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.host.current()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        self.host
            .current()
            .extensions()
            .into_iter()
            .map(|info| ExtensionHostInfo {
                id: info.id.as_str().to_string(),
                name: info.name,
                version: info.version,
                source: String::new(),
                api_version: Some(loom_ext::EXTENSION_API_VERSION.to_string()),
                capabilities: Vec::new(),
                errors: Vec::new(),
            })
            .collect()
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        self.host
            .current()
            .errors()
            .into_iter()
            .map(|error| ExtensionHostError {
                source: error
                    .extension_id
                    .map(|id| id.as_str().to_string())
                    .unwrap_or_default(),
                message: error.message,
            })
            .collect()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn host_capabilities(&self) -> HostCapabilities {
        self.host.host_capabilities()
    }

    fn set_session_scope(&self, _session_id: String, _scope: ExecutionScope) {}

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
        self.host.current()
    }

    fn reload_with_package_dirs(
        &self,
        _package_dirs: Vec<PathBuf>,
        _host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        self.host.current()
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

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        Vec::new()
    }
}

fn control_manifest() -> ExtensionManifest {
    ExtensionManifest {
        name: "control-ext".to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: vec![EVENT_SUBSCRIBE.to_string(), SESSION_CONTROL.to_string()],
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

struct ControlFactory {
    records: Arc<Mutex<Vec<SettledRecord>>>,
    created: Arc<AtomicUsize>,
}

impl ExtensionHostFactory for ControlFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        let Some(sink) = request.session_control_sink.clone() else {
            return Err(LoomError::new(
                loom_core::ErrorKind::Config,
                "runtime did not provide a session control sink",
            ));
        };
        let host =
            ExtensionHost::new(request.host_capabilities.clone()).with_session_control_sink(sink);
        let mut builder = host.begin_generation();
        {
            let mut api = builder.begin_extension("control-ext", control_manifest())?;
            api.on_settled(Arc::new(RecordingSettled {
                records: Arc::clone(&self.records),
            }))?;
        }
        builder.publish()?;
        Ok(Arc::new(StaticRuntimeHost { host }))
    }
}

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "embed-model",
        "openai",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            pricing: None,
        },
    ));
    catalog
}

fn response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

fn session_builder(
    workspace: &std::path::Path,
    provider: Arc<ScriptedProvider>,
    records: Arc<Mutex<Vec<SettledRecord>>>,
    created: Arc<AtomicUsize>,
) -> EmbeddingBuilder {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    EmbeddingBuilder::new(workspace)
        .with_config(RuntimeConfig {
            model: Some("embed-model".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_state_dir_name(STATE_DIR_NAME)
        .with_provider(provider)
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(keys)
        .with_extension_host_factory(Arc::new(ControlFactory { records, created }))
}

#[tokio::test]
async fn embedded_turn_dispatches_settled_and_applies_shutdown_control() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let records = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![response("reply")]));
    let builder = session_builder(
        &workspace,
        provider,
        Arc::clone(&records),
        Arc::clone(&created),
    );
    let mut session = builder.build_session().expect("session");
    assert_eq!(created.load(Ordering::SeqCst), 1);

    let reason = session.run_prompt("hello").await.expect("turn");
    assert_eq!(reason, AgentEndReason::Completed);

    let records = records.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].trigger.as_deref(), Some("user"));
    assert_eq!(records[0].reason, Some(AgentEndReason::Completed));
    assert_eq!(records[0].error, None);
    assert!(
        session.session().extension_runtime().is_shutdown(),
        "control requests issued by settled handlers must be drained after dispatch"
    );
}

#[tokio::test]
async fn embedded_run_turn_reports_error_reason_to_settled_handlers() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let records = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("provider failed"),
    )]]));
    let builder = session_builder(
        &workspace,
        provider,
        Arc::clone(&records),
        Arc::clone(&created),
    );
    let mut session = builder.build_session().expect("session");

    let mut events = Vec::new();
    let reason = session
        .run_prompt_with_events("hello", &mut |event| events.push(event.clone()))
        .await
        .expect("agent error ends the turn with an error reason");
    assert_eq!(reason, AgentEndReason::Error);

    let records = records.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].trigger.as_deref(), Some("user"));
    assert_eq!(records[0].reason, Some(AgentEndReason::Error));
    assert_eq!(records[0].error, None);
    assert!(session.session().extension_runtime().is_shutdown());
}
