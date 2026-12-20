use std::sync::Arc;

use loom_core::{Message, ModelEvent};
use loom_embed::{
    Embedding, EmbeddingBuilder, ErrorKind, ExtensionHostFactory, ExtensionHostOption,
    ExtensionHostRequest, ExtensionRuntimeHost, LoomError, ModelCapabilities, ModelCatalog,
    ModelInfo, RuntimeConfig,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

struct RejectingFactory;

impl ExtensionHostFactory for RejectingFactory {
    fn create(
        &self,
        _request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "injected extension factory called",
        ))
    }
}

fn test_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "catalog-a",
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

fn test_builder(workspace: &std::path::Path) -> EmbeddingBuilder {
    Embedding::builder(workspace)
        .with_config(RuntimeConfig {
            model: Some("catalog-a".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
}

#[test]
fn builder_forwards_custom_extension_host_factory() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let builder = test_builder(&workspace).with_extension_host_factory(Arc::new(RejectingFactory));
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Custom(_)
    ));
    assert!(builder.session_options().extension_host.is_some());
    let error = builder.build_session().err().expect("factory error");
    assert_eq!(error.kind, ErrorKind::Config);
    assert_eq!(error.message, "injected extension factory called");
}

#[tokio::test]
async fn builder_without_extensions_disables_host_and_completes_turn() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "ok".to_string(),
        },
        ModelEvent::Message(Message::assistant_text("ok")),
    ]]));
    let builder = test_builder(&workspace)
        .without_extensions()
        .with_provider(provider);
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Disabled
    ));
    assert!(builder.session_options().extension_host.is_none());
    let mut session = builder.build_session().expect("disabled session");
    assert!(session.services().extension_host_factory().is_none());
    let mut events = Vec::new();
    let reason = session
        .run_prompt_with_events("hello", &mut |event| events.push(event.clone()))
        .await
        .expect("turn completes without extensions");
    assert_eq!(reason, loom_embed::AgentEndReason::Completed);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, loom_embed::AgentEvent::MessageEnd { .. }))
    );
}

#[test]
fn builder_with_explicit_extension_host_option_is_forwarded() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let builder = test_builder(&workspace).with_extension_host(ExtensionHostOption::Disabled);
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Disabled
    ));
    assert!(builder.session_options().extension_host.is_none());
    assert!(builder.build_session().is_ok());
}
