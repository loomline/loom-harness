//! Phase 4 regression tests for `loom-embed`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentInput, Hook, LoomError, Message, Middleware, ModelEvent, ModelProvider,
    Tool, ToolOrigin,
};
#[cfg(any(feature = "app-server", not(feature = "scripting")))]
use loom_embed::RuntimeHooks;
use loom_embed::{
    EmbeddingBuilder, ErrorKind, ExtensionHostOption, MemoryApiKeyStore, ModelCapabilities,
    ModelCatalog, ModelInfo, RuntimeConfig,
};
use loom_ext::{
    CommandInfo, EVENT_SUBSCRIBE, ExecutionScope, ExtensionContext, ExtensionEvent, ExtensionHost,
    ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo, ExtensionHostRequest,
    ExtensionManifest, ExtensionRuntimeHost, ExtensionSnapshot, HostCapabilities, InputDelivery,
    NestedToolExecutor, RuntimeInputRequest, ScopedExtensionRuntime, SessionShutdownReason,
    SessionStartReason, SettledHandler, TURN_REQUEST,
};
use loom_resources::ResourceDiscoveryHook;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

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

fn base_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    }
}

fn memory_keys() -> Arc<MemoryApiKeyStore> {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    keys
}

#[tokio::test]
async fn in_memory_builder_runs_turn_without_state_dir_or_workspace_root() {
    let missing_store = EmbeddingBuilder::in_memory()
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])));
    let error = missing_store
        .build_session()
        .err()
        .expect("missing session store must fail closed");
    assert_eq!(error.kind, ErrorKind::Config);

    let missing_blobs = EmbeddingBuilder::in_memory()
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])));
    let error = missing_blobs
        .build_session()
        .err()
        .expect("missing blob store must fail closed");
    assert_eq!(error.kind, ErrorKind::Config);

    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let provider = Arc::new(ScriptedProvider::new(vec![response("in-memory ok")]));

    let builder = EmbeddingBuilder::in_memory()
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(store.clone())
        .with_blob_store(blobs.clone())
        .with_api_key_store(memory_keys())
        .with_provider(provider);

    assert!(builder.is_in_memory());
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Disabled
    ));

    let mut session = builder.build_session().expect("in-memory session");
    assert!(session.session().extension_runtime_opt().is_none());
    assert!(session.workspace().as_os_str().is_empty());

    let reason = session.run_prompt("hello").await.expect("in-memory turn");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(
        session.session().extension_runtime_opt().is_none(),
        "in-memory zero-extension turn must not allocate a lazy ExtensionRuntime"
    );
    assert!(!store.entries("session-1").unwrap().is_empty());

    #[cfg(feature = "app-server")]
    {
        let server_config = builder
            .try_server_config()
            .expect("in-memory server config");
        assert!(server_config.workspace.is_none());
        assert!(server_config.ignored_search_names.is_empty());
        assert!(!server_config.capabilities.extensions);
        assert!(!server_config.capabilities.plan);
    }
}

#[cfg(feature = "app-server")]
#[test]
fn without_extensions_mirrors_disabled_capabilities_and_state_dir_ignore() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let builder = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".custom-state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();

    let server_config = builder.try_server_config().expect("server config");
    assert!(!server_config.capabilities.extensions);
    assert!(!server_config.capabilities.plan);
    assert!(!server_config.capabilities.ui_descriptors);
    assert!(!server_config.capabilities.ui_rich_documents);
    assert!(!server_config.capabilities.ui_resources);
    assert_eq!(
        server_config.ignored_search_names,
        vec![".custom-state".to_string()]
    );

    let config_disabled = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".custom-state")
        .with_config(RuntimeConfig {
            extensions_enabled: Some(false),
            ..base_config()
        })
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .try_server_config()
        .expect("config-disabled server config");
    assert!(!config_disabled.capabilities.extensions);
    assert!(!config_disabled.capabilities.plan);
    assert!(!config_disabled.capabilities.ui_descriptors);
    assert!(!config_disabled.capabilities.ui_rich_documents);
    assert!(!config_disabled.capabilities.ui_resources);

    let hooked = builder
        .clone()
        .with_custom_permission_modes(["audit"])
        .with_server_config_hook(|mut cfg| {
            cfg.ignored_search_names.push(".extra-ignore".to_string());
            cfg
        })
        .try_server_config()
        .expect("hooked server config");
    assert_eq!(
        hooked.ignored_search_names,
        vec![".custom-state".to_string(), ".extra-ignore".to_string()]
    );
    assert!(
        hooked
            .capabilities
            .permission_modes
            .contains(&"audit".to_string())
    );

    let custom_caps = loom_embed::BackendCapabilities {
        plan: true,
        extensions: true,
        ..loom_embed::BackendCapabilities::default()
    };
    let overridden = builder
        .with_server_capabilities(custom_caps.clone())
        .try_server_config()
        .expect("overridden server config");
    assert_eq!(overridden.capabilities, custom_caps);
}

#[cfg(feature = "app-server")]
#[test]
fn plan_capability_enables_when_host_supplies_plan_state() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let hooks =
        RuntimeHooks::default().with_plan_state(Arc::new(loom_embed::SimplePlanState::new()));
    let config = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_hooks(hooks)
        .try_server_config()
        .expect("plan server config");
    assert!(config.capabilities.plan);
}

#[cfg(feature = "mcp")]
#[test]
fn with_mcp_config_and_settings_populate_session_options() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let config_path = dir.path().join("mcp.toml");
    let mcp_config = loom_embed::McpConfig::paths(Some(config_path.clone()), None, false);
    let options = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_mcp_config(mcp_config)
        .session_options();
    let resolved = options.mcp_config.expect("mcp_config populated");
    assert_eq!(resolved.user_config_path(), Some(config_path.as_path()));

    let settings_options = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_mcp_settings(loom_embed::McpSettings::default())
        .session_options();
    assert!(settings_options.mcp_config.is_some());
}

#[test]
fn extension_features_and_custom_permission_modes_are_forwarded() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let options = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_extension_features(["voice"])
        .with_extension_feature("canvas")
        .with_custom_permission_modes(["review"])
        .session_options();

    assert!(options.extension_features.contains(&"voice".to_string()));
    assert!(options.extension_features.contains(&"canvas".to_string()));
    assert_eq!(options.custom_permission_modes, vec!["review".to_string()]);

    #[cfg(feature = "scripting")]
    assert!(
        options
            .extension_features
            .contains(&"scripting".to_string()),
        "default scripting host must advertise feature:scripting"
    );
    #[cfg(not(feature = "scripting"))]
    assert!(
        !options.extensions_disabled,
        "ExtensionHostOption::Default without scripting must not disable preloaded hosts"
    );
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
    scope_calls: AtomicUsize,
}

#[async_trait]
impl ExtensionRuntimeHost for StaticRuntimeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.host.current()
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
        self.host.host_capabilities()
    }

    fn set_session_scope(&self, _session_id: String, _scope: ExecutionScope) {
        self.scope_calls.fetch_add(1, Ordering::SeqCst);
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

#[cfg(not(feature = "scripting"))]
#[test]
fn default_host_option_without_scripting_keeps_preloaded_host_enabled() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let host = Arc::new(StaticRuntimeHost {
        host: ExtensionHost::new(HostCapabilities::standard()),
        scope_calls: AtomicUsize::new(0),
    });
    let scope = ExecutionScope {
        session_id: "session-1".to_string(),
        agent_id: "main".to_string(),
        parent_session_id: None,
        agent_kind: loom_ext::AgentKind::Main,
        model: Some("embed-model".to_string()),
        trigger: None,
        background_work: loom_ext::BackgroundWorkSummary::default(),
        host: Default::default(),
    };
    let hooks = RuntimeHooks::default().with_extension_host(host.clone(), scope);

    let session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_hooks(hooks)
        .build_session()
        .expect("preloaded host session");

    assert!(session.session().extension_host().is_some());
    assert!(
        host.scope_calls.load(Ordering::SeqCst) >= 1,
        "preloaded host must receive session scope updates"
    );
}

#[cfg(feature = "extensions")]
#[test]
fn with_composite_host_attaches_host_to_embedded_session() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let composite = Arc::new(loom_embed::CompositeExtensionHost::builder().build());
    let builder = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_composite_host(Arc::clone(&composite));

    assert!(builder.session_options().composite_host.is_some());
    let session = builder.build_session().expect("composite session");
    let attached = session
        .session()
        .composite_host()
        .expect("composite host attached");
    assert!(Arc::ptr_eq(attached, &composite));
}

struct WakeOnceSettled {
    fired: Arc<AtomicBool>,
}

#[async_trait]
impl SettledHandler for WakeOnceSettled {
    async fn on_settled(
        &self,
        _event: &ExtensionEvent,
        _ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        if self.fired.swap(true, Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(RuntimeInputRequest::new(
            "wake-test",
            InputDelivery::StartIfIdle,
            "wake-once-key",
            AgentInput::text("continue from settled"),
        )))
    }
}

struct WakeFactory {
    fired: Arc<AtomicBool>,
}

fn wake_manifest() -> ExtensionManifest {
    ExtensionManifest {
        name: "wake-ext".to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: vec![EVENT_SUBSCRIBE.to_string(), TURN_REQUEST.to_string()],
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

impl ExtensionHostFactory for WakeFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        let host = ExtensionHost::new(request.host_capabilities.clone());
        let mut builder = host.begin_generation();
        {
            let mut api = builder.begin_extension("wake-ext", wake_manifest())?;
            api.on_settled(Arc::new(WakeOnceSettled {
                fired: Arc::clone(&self.fired),
            }))?;
        }
        builder.publish()?;
        Ok(Arc::new(StaticRuntimeHost {
            host,
            scope_calls: AtomicUsize::new(0),
        }))
    }
}

#[tokio::test]
async fn run_turn_with_settled_drives_admitted_wake_continuation_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        response("primary reply"),
        response("wake reply"),
    ]));
    let store = Arc::new(MemorySessionStore::new());
    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(store.clone())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider.clone())
        .with_extension_host_factory(Arc::new(WakeFactory {
            fired: Arc::new(AtomicBool::new(false)),
        }))
        .build_session()
        .expect("wake session");

    let reason = session.run_prompt("initial").await.expect("turn with wake");
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        provider.requests().len(),
        2,
        "admitted wake input from agent_settled must run a continuation turn"
    );
    assert!(
        session.take_wake_inputs().is_empty(),
        "wake queue must be drained after continuation turn runs"
    );
    let transcript = session.session().project().expect("project");
    assert!(transcript.iter().any(|msg| {
        msg.content.iter().any(
            |block| matches!(block, loom_core::ContentBlock::Text { text } if text == "wake reply"),
        )
    }));
}
