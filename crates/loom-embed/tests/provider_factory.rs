//! Offline proof tests for `EmbeddingBuilder::with_provider_factory`.

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEndReason, ErrorKind, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    ModelStream,
};
use loom_embed::{
    EmbeddingBuilder, MemoryApiKeyStore, ModelCapabilities, ModelCatalog, ModelInfo,
    ProviderFactory, ProviderSpec, RuntimeConfig, WireAdapter, WireApi,
};
use loom_providers::{Modality, StructuredOutputSupport};
use loom_testing::{MemoryBlobStore, MemorySessionStore};

fn text_caps() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 32_000,
        max_output_tokens: 4_096,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
        ..Default::default()
    }
}

struct RecordingProvider {
    name: String,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.calls.lock().unwrap().push(request.model);
        let reply = Message::assistant_text("embed custom wire ok");
        Box::pin(futures::stream::iter(vec![ModelEvent::Message(reply)]))
    }
}

struct CustomWireAdapter {
    calls: Arc<Mutex<Vec<String>>>,
}

impl WireAdapter for CustomWireAdapter {
    fn api(&self) -> WireApi {
        WireApi::Custom("embed-wire".to_string())
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo::new("embed-model", "embed-gw", text_caps()).with_api(self.api())]
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        Ok(Arc::new(RecordingProvider {
            name: spec.config.provider.clone(),
            calls: Arc::clone(&self.calls),
        }))
    }
}

#[tokio::test]
async fn embedding_builder_uses_custom_provider_factory_adapter() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::new();
    factory.register(Arc::new(CustomWireAdapter {
        calls: Arc::clone(&calls),
    }));

    let config = RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("embed-gw".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let mut session = EmbeddingBuilder::in_memory()
        .with_config(config)
        .with_provider_factory(Arc::new(factory))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .build_session()
        .expect("custom factory should resolve default model and build provider");

    assert!(session.model_catalog().get("embed-model").is_some());
    assert!(session.model_catalog().get("gpt-4o").is_none());
    let reason = session.run_prompt("hello").await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(calls.lock().unwrap().as_slice(), &["embed-model"]);
}

#[test]
fn embedding_builder_empty_provider_factory_disables_builtins() {
    let config = RuntimeConfig {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "sk-test");
    let err = match EmbeddingBuilder::in_memory()
        .with_config(config)
        .with_model_catalog(ModelCatalog::builtin())
        .with_provider_factory(Arc::new(ProviderFactory::new()))
        .with_api_key_store(Arc::new(keys))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .build_session()
    {
        Ok(_) => panic!("empty factory must reject built-in openai adapter"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
}
