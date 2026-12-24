//! Secondary-host proof tests for `ProviderFactory` with zero
//! `loom-coding-agent` dependency.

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
use tempfile::tempdir;

fn text_caps() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 64_000,
        max_output_tokens: 4_096,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
    }
}

struct RecordingProvider {
    name: String,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl ModelProvider for RecordingProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.calls
            .lock()
            .unwrap()
            .push((self.name.clone(), request.model.clone()));
        let reply = Message::assistant_text(format!("{}:{}", self.name, request.model));
        Box::pin(futures::stream::iter(vec![ModelEvent::Message(reply)]))
    }
}

struct SecondaryWireAdapter {
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl WireAdapter for SecondaryWireAdapter {
    fn api(&self) -> WireApi {
        WireApi::Custom("secondary-wire".to_string())
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        vec![
            ModelInfo::new("secondary-fast", "sec-gw", text_caps()).with_api(self.api()),
            ModelInfo::new("secondary-deep", "sec-gw", text_caps()).with_api(self.api()),
        ]
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        Ok(Arc::new(RecordingProvider {
            name: spec.config.provider.clone(),
            calls: Arc::clone(&self.calls),
        }))
    }
}

#[tokio::test]
async fn custom_wire_adapter_runs_turn_and_handles_switch_model_without_coding_agent() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut factory = ProviderFactory::builtin();
    factory.register(Arc::new(SecondaryWireAdapter {
        calls: Arc::clone(&calls),
    }));

    let config = RuntimeConfig {
        model: Some("secondary-fast".to_string()),
        provider: Some("sec-gw".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };

    let mut session = EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".secondary")
        .with_config(config)
        .with_provider_factory(Arc::new(factory))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions()
        .build_session()
        .expect("secondary wire adapter builds session");

    assert!(session.model_catalog().get("secondary-fast").is_some());
    assert!(session.model_catalog().get("secondary-deep").is_some());
    let reason = session.run_prompt("first").await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    session
        .switch_model("secondary-deep")
        .expect("switch_model onto custom wire adapter model");
    let reason = session.run_prompt("second").await.unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            ("sec-gw".to_string(), "secondary-fast".to_string()),
            ("sec-gw".to_string(), "secondary-deep".to_string()),
        ]
    );
}

#[test]
fn empty_provider_factory_disables_builtins_and_fails_closed() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let keys = MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "sk-unused");
    let config = RuntimeConfig {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let err = match EmbeddingBuilder::new(&workspace)
        .with_state_dir_name(".secondary")
        .with_config(config)
        .with_model_catalog(ModelCatalog::builtin())
        .with_provider_factory(Arc::new(ProviderFactory::new()))
        .with_api_key_store(Arc::new(keys))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions()
        .build_session()
    {
        Ok(_) => panic!("empty factory must disable built-in adapters"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Config);
}
