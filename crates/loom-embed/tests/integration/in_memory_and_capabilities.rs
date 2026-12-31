//! Phase 4 regression tests for `loom-embed`.

use std::sync::Arc;
#[cfg(feature = "extensions")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "extensions")]
use async_trait::async_trait;
use loom_core::{AgentEndReason, Message, ModelEvent};
#[cfg(feature = "extensions")]
use loom_core::{AgentInput, CancellationToken, LoomError};
use loom_embed::{
    EmbeddingBuilder, ErrorKind, ExtensionHostOption, MemoryApiKeyStore, ModelCapabilities,
    ModelCatalog, ModelInfo, RuntimeConfig,
};
#[cfg(feature = "extensions")]
use loom_embed::{ExtensionHostSpec, LifecycleEvent};
#[cfg(feature = "extensions")]
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, EVENT_SUBSCRIBE, ExtensionContribution,
    ExtensionOrigin, HostServiceRouter, InputDelivery, InputRequest, SERVICE_INPUT_ADMISSION,
    ServiceCall, TURN_REQUEST,
};
#[cfg(feature = "extensions")]
use loom_ext_host::{NativeExtension, StaticRustAdapter};
#[cfg(feature = "extensions")]
use loom_runtime::InMemoryRuntimeSource;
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
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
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
    #[cfg(feature = "extensions")]
    assert!(session.session().extension_controller().is_none());
    assert!(session.workspace().as_os_str().is_empty());

    let reason = session.run_prompt("hello").await.expect("in-memory turn");
    assert_eq!(reason, AgentEndReason::Completed);
    #[cfg(feature = "extensions")]
    assert!(
        session.session().extension_controller().is_none(),
        "in-memory zero-extension turn must not allocate an extension controller"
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
        extensions: true,
        ..loom_embed::BackendCapabilities::default()
    };
    let overridden = builder
        .with_server_capabilities(custom_caps.clone())
        .try_server_config()
        .expect("overridden server config");
    assert_eq!(overridden.capabilities, custom_caps);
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

#[cfg(all(feature = "extensions", not(feature = "scripting")))]
#[test]
fn default_host_option_without_scripting_keeps_preloaded_host_enabled() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let composite = Arc::new(loom_embed::CompositeExtensionHost::builder().build());
    let session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_composite_host(Arc::clone(&composite))
        .build_session()
        .expect("preloaded host session");

    let attached = session
        .session()
        .composite_host()
        .expect("composite host stays enabled without scripting");
    assert!(Arc::ptr_eq(attached, &composite));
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

    assert!(builder.session_options().extension_host.is_some());
    let session = builder.build_session().expect("composite session");
    let attached = session
        .session()
        .composite_host()
        .expect("composite host attached");
    assert!(Arc::ptr_eq(attached, &composite));
}

#[cfg(feature = "extensions")]
struct WakeOnceExt {
    fired: Arc<AtomicBool>,
}

#[cfg(feature = "extensions")]
#[async_trait]
impl NativeExtension for WakeOnceExt {
    fn id(&self) -> &str {
        "wake-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("wake-ext")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "wake-ext".to_string(),
            name: "wake-ext".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: vec![EVENT_SUBSCRIBE.to_string(), TURN_REQUEST.to_string()],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new("wake-ext", self.origin()))
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if matches!(event, LifecycleEvent::AgentSettled { .. })
            && !self.fired.swap(true, Ordering::SeqCst)
        {
            let req = InputRequest::new(
                "wake-test",
                InputDelivery::StartIfIdle,
                "wake-once-key",
                AgentInput::text("continue from settled"),
            );
            let _ = router
                .invoke(ServiceCall {
                    extension_id: "wake-ext".to_string(),
                    generation,
                    scope,
                    cancel: CancellationToken::new(),
                    service: SERVICE_INPUT_ADMISSION.to_string(),
                    method: "request_input".to_string(),
                    params: serde_json::to_value(&req).unwrap(),
                    lease: None,
                })
                .await
                .map_err(|err| err.to_loom_error())?;
        }
        Ok(())
    }
}

#[cfg(feature = "extensions")]
#[tokio::test]
async fn run_turn_with_settled_drives_admitted_wake_continuation_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let ext = Arc::new(WakeOnceExt {
        fired: Arc::new(AtomicBool::new(false)),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let source = Arc::new(InMemoryRuntimeSource::new(adapter.extension_specs()));
    let spec = ExtensionHostSpec::new()
        .with_default_runtime("native")
        .with_adapter(adapter)
        .with_source(source);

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
        .with_extension_host_spec(spec)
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

#[test]
fn with_options_and_configure_options_without_extensions_stay_disabled() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let via_with = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_options(loom_embed::SessionOptions::new().without_extensions());

    let opts = via_with.session_options();
    assert!(opts.extensions_disabled);
    #[cfg(feature = "extensions")]
    assert!(opts.extension_host.is_none());

    #[cfg(feature = "app-server")]
    {
        let server_config = via_with.try_server_config().expect("server config");
        assert!(!server_config.capabilities.extensions);
        assert!(!server_config.capabilities.ui_descriptors);
        assert!(!server_config.capabilities.ui_rich_documents);
        assert!(!server_config.capabilities.ui_resources);
    }

    let via_configure = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .configure_options(|opts| {
            *opts = opts.clone().without_extensions();
        });

    let configured_opts = via_configure.session_options();
    assert!(configured_opts.extensions_disabled);
    #[cfg(feature = "extensions")]
    assert!(configured_opts.extension_host.is_none());

    #[cfg(feature = "app-server")]
    {
        let server_config = via_configure.try_server_config().expect("server config");
        assert!(!server_config.capabilities.extensions);
        assert!(!server_config.capabilities.ui_descriptors);
        assert!(!server_config.capabilities.ui_rich_documents);
        assert!(!server_config.capabilities.ui_resources);
    }
}

#[cfg(feature = "extensions")]
#[test]
fn with_options_custom_extension_host_spec_and_composite_survive() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let custom_spec = ExtensionHostSpec::new().with_default_runtime("custom-rt");
    let builder = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_options(loom_embed::SessionOptions::new().with_extension_host_spec(custom_spec));

    let opts = builder.session_options();
    assert!(!opts.extensions_disabled);
    let resolved_spec = opts
        .extension_host
        .expect("custom extension host spec must survive session_options()");
    assert_eq!(resolved_spec.default_runtime.as_deref(), Some("custom-rt"));
    assert!(
        !opts.extension_features.iter().any(|f| f == "scripting"),
        "default scripting feature must not be injected over a custom host spec"
    );

    let composite = Arc::new(loom_embed::CompositeExtensionHost::builder().build());
    let composite_builder = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .with_options(
            loom_embed::SessionOptions::new().with_composite_host(Arc::clone(&composite)),
        );

    let session = composite_builder
        .build_session()
        .expect("composite host from with_options");
    let attached = session
        .session()
        .composite_host()
        .expect("composite host attached via with_options");
    assert!(Arc::ptr_eq(attached, &composite));
}
