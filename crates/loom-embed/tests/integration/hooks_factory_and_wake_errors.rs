//! Acceptance tests for `EmbeddingBuilder::with_hooks_factory`, server
//! builder forwarding, and `run_turn_with_settled` wake error reporting
//! without `loom-coding-agent`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ErrorKind, LoomError, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream,
};
use loom_embed::{
    EmbeddingBuilder, LifecycleEvent, MemoryApiKeyStore, ModelCapabilities, ModelCatalog,
    ModelInfo, RuntimeConfig,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, EVENT_SUBSCRIBE, ExtensionContribution,
    ExtensionOrigin, HostServiceRouter, InputDelivery, InputRequest, SERVICE_INPUT_ADMISSION,
    ServiceCall, TURN_REQUEST,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::{ExtensionHostSpec, InMemoryRuntimeSource, RuntimeHooks};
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

struct FailOnSecondProvider {
    calls: AtomicUsize,
}

impl ModelProvider for FailOnSecondProvider {
    fn name(&self) -> &str {
        "fail-on-second"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            let msg = Message::assistant_text("primary ok");
            Box::pin(futures::stream::iter(vec![ModelEvent::Message(msg)]))
        } else {
            let err =
                LoomError::new(ErrorKind::Upstream, "wake continuation boom").with_retryable(false);
            Box::pin(futures::stream::iter(vec![ModelEvent::Error(err)]))
        }
    }
}

struct WakeExt {
    fired: Arc<AtomicBool>,
}

#[async_trait]
impl NativeExtension for WakeExt {
    fn id(&self) -> &str {
        "wake-err"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("wake-err")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "wake-err".to_string(),
            name: "wake-err".to_string(),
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
        Ok(ExtensionContribution::new("wake-err", self.origin()))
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
                "wake-err",
                InputDelivery::StartIfIdle,
                "wake-key-once",
                AgentInput::text("wake once"),
            );
            let _ = router
                .invoke(ServiceCall {
                    extension_id: "wake-err".to_string(),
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

#[cfg(feature = "app-server")]
#[tokio::test]
async fn hooks_factory_invoked_per_session_in_session_factory() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let builder = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
        .without_extensions()
        .with_hooks_factory(move |_req| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            RuntimeHooks::default()
        });

    let factory = builder.session_factory().expect("session factory");
    let _b1 = factory(loom_app_server::BackendRequest {
        session_id: None,
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .expect("first backend");
    let _b2 = factory(loom_app_server::BackendRequest {
        session_id: None,
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .expect("second backend");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[cfg(feature = "extensions")]
#[tokio::test]
async fn run_turn_with_settled_surfaces_wake_continuation_error() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let ext = Arc::new(WakeExt {
        fired: Arc::new(AtomicBool::new(false)),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let source = Arc::new(InMemoryRuntimeSource::new(adapter.extension_specs()));
    let spec = ExtensionHostSpec::new()
        .with_default_runtime("native")
        .with_adapter(adapter)
        .with_source(source);

    let provider = Arc::new(FailOnSecondProvider {
        calls: AtomicUsize::new(0),
    });
    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".state")
        .with_config(base_config())
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(memory_keys())
        .with_provider(provider)
        .with_extension_host_spec(spec)
        .build_session()
        .expect("session");

    let err = session
        .run_prompt("initial")
        .await
        .expect_err("wake continuation failure must propagate");
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert!(err.message.contains("wake continuation boom"));
}
