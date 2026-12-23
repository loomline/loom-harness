use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{Message, ModelEvent};
use loom_embed::{
    Embedding, EmbeddingBuilder, ErrorKind, ExtensionHostOption, ExtensionHostSpec, LoomError,
    ModelCapabilities, ModelCatalog, ModelInfo, RuntimeConfig,
};
use loom_runtime::{ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

struct RejectingSource;

#[async_trait]
impl RuntimeExtensionSource for RejectingSource {
    async fn discover(
        &self,
        _ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        Err(LoomError::new(
            ErrorKind::Config,
            "injected extension source called",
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
            structured_output: Default::default(),
            pricing: None,
        },
    ));
    catalog
}

const STATE_DIR_NAME: &str = ".embed-state";

fn test_builder(workspace: &std::path::Path) -> EmbeddingBuilder {
    Embedding::builder(workspace)
        .with_config(RuntimeConfig {
            model: Some("catalog-a".to_string()),
            provider: Some("openai".to_string()),
            ..RuntimeConfig::default()
        })
        .with_state_dir_name(STATE_DIR_NAME)
        .with_model_catalog(test_catalog())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(Arc::new(ScriptedProvider::new(vec![])))
}

#[test]
fn builder_forwards_custom_extension_host_spec() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let spec = ExtensionHostSpec::new().with_source(Arc::new(RejectingSource));
    let builder = test_builder(&workspace).with_extension_host_spec(spec);
    assert!(matches!(
        builder.extension_host_option(),
        ExtensionHostOption::Custom(_)
    ));
    assert!(builder.session_options().extension_host.is_some());
    let error = builder.build_session().err().expect("source error");
    assert_eq!(error.kind, ErrorKind::Config);
    assert_eq!(error.message, "injected extension source called");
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
    assert!(session.services().extension_host_spec().is_none());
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

struct CountingValidator {
    calls: Arc<AtomicUsize>,
}

impl loom_embed::PackageValidator for CountingValidator {
    fn validate(
        &self,
        _manifest: &loom_ext::abi::AbiManifest,
        _package_dir: &std::path::Path,
    ) -> loom_packages::PackageResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn package_validator_defaults_to_lua_with_scripting_and_can_be_overridden() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let builder = test_builder(&workspace);
    let default = builder.session_options().package_validator;

    #[cfg(feature = "scripting")]
    assert!(
        default.is_some(),
        "scripting feature enables the default Lua package validator"
    );
    #[cfg(not(feature = "scripting"))]
    assert!(
        default.is_none(),
        "without scripting there is no default package validator"
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let overridden = builder
        .with_package_validator(Arc::new(CountingValidator {
            calls: Arc::clone(&calls),
        }))
        .session_options()
        .package_validator
        .expect("explicit validator overrides the default");
    let manifest = loom_ext::abi::parse_abi_manifest_toml("name = \"pkg\"\nversion = \"1.0.0\"\n")
        .expect("manifest");
    overridden
        .validate(&manifest, &workspace)
        .expect("validator");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
