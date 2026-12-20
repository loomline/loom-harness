use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{AgentEvent, LoomError, ModelProvider};
use loom_ext::{ExtensionHostFactory, ExtensionHostRequest, ExtensionRuntimeHost};
use loom_providers::{MemoryApiKeyStore, ProviderRequestContext};
use loom_runtime::{
    Clock, EnvKeys, SessionEventSink, SessionOptions, SessionPaths, SessionServices, no_env,
    resolve_model, session_services,
};
use loom_session::Summarizer;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

struct FixedClock;
impl Clock for FixedClock {
    fn now_unix_ms(&self) -> u64 {
        42
    }
}

struct CountingSink(AtomicUsize);
impl SessionEventSink for CountingSink {
    fn on_event(&self, _event: &AgentEvent) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct StubSummarizer;
#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[loom_core::Message]) -> Result<String, LoomError> {
        Ok("stub".to_string())
    }
}

struct UnusedExtensionFactory;
impl ExtensionHostFactory for UnusedExtensionFactory {
    fn create(
        &self,
        _request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        Err(LoomError::config("not used in test"))
    }
}

#[test]
fn session_paths_derive_layout_and_config_helpers() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config = dir.path().join("config");
    let paths = SessionPaths::new(&workspace, "host-state").with_config_dir(&config);
    assert_eq!(paths.workspace(), workspace);
    assert_eq!(paths.config_dir(), Some(config.as_path()));
    assert_eq!(paths.state_dir(), workspace.join("host-state"));
    assert_eq!(
        paths.sessions_dir("sessions"),
        workspace.join("host-state").join("sessions")
    );
    assert_eq!(
        paths.project_config_path(),
        workspace.join("host-state").join("config.toml")
    );
    assert_eq!(paths.user_config_path(), Some(config.join("config.toml")));
    assert_eq!(paths.user_path("skills"), Some(config.join("skills")));

    let layout = paths.layout();
    assert_eq!(layout.workspace_root(), workspace.as_path());
    assert_eq!(layout.config_dir(), Some(config.as_path()));
    assert_eq!(layout.state_dir(), workspace.join("host-state"));
}

#[test]
fn session_paths_without_config_dir_omit_user_paths() {
    let dir = tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".state");
    assert_eq!(paths.config_dir(), None);
    assert_eq!(paths.layout().config_dir(), None);
    assert_eq!(paths.user_config_path(), None);
    assert_eq!(paths.user_path("skills"), None);
}

#[tokio::test]
async fn services_defaults_use_explicit_paths_and_disable_extensions() {
    let dir = tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), "host-state");
    let services = session_services(paths, SessionOptions::new());
    assert_eq!(services.workspace(), dir.path());
    assert_eq!(services.config_dir(), None);
    assert_eq!(services.layout().state_dir(), dir.path().join("host-state"));
    assert!(services.extension_host_factory().is_none());
    assert!(services.user_config_path().is_none());
    assert!(services.injected_summarizer().is_none());
    assert!(services.mcp_oauth_store().is_none());
    assert!(services.event_sink().is_none());
    assert!(services.base_model_catalog().get("anything").is_none());
    assert!(services.clock().now_unix_ms() > 0);
    assert!(
        services
            .header_hook()
            .headers(&ProviderRequestContext {
                provider: "anthropic".into(),
                model: "m".into(),
            })
            .unwrap()
            .is_empty()
    );

    let artifact = services.blob_store().put(b"hello".to_vec()).await.unwrap();
    let digest = loom_artifacts::sha256_hex(b"hello");
    assert_eq!(artifact.sha256.as_deref(), Some(digest.as_str()));
    assert!(
        dir.path()
            .join("host-state")
            .join("blobs")
            .join(&digest)
            .is_file()
    );
    assert!(dir.path().join("host-state").exists());
}

#[tokio::test]
async fn services_injected_options_override_defaults() {
    let dir = tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), "host-state")
        .with_config_dir(dir.path().join("paths-config"));
    let override_config = dir.path().join("override-config");
    let api_keys = Arc::new(MemoryApiKeyStore::new());
    api_keys.insert("CUSTOM_KEY", "secret");
    let summarizer: Arc<dyn Summarizer> = Arc::new(StubSummarizer);
    let sink = Arc::new(CountingSink(AtomicUsize::new(0)));
    let factory: Arc<dyn ExtensionHostFactory> = Arc::new(UnusedExtensionFactory);

    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_summarizer(summarizer.clone())
        .with_api_key_store(api_keys.clone())
        .with_config_dir(&override_config)
        .with_clock(Arc::new(FixedClock))
        .with_event_sink(sink.clone())
        .with_extension_host_factory(factory.clone());

    let services = SessionServices::new(paths, options);
    assert_eq!(services.config_dir(), Some(override_config.as_path()));
    assert_eq!(
        services.layout().config_dir(),
        Some(override_config.as_path())
    );
    assert_eq!(
        services.user_config_path(),
        Some(override_config.join("config.toml"))
    );
    assert_eq!(
        services.api_key_store().get("CUSTOM_KEY").as_deref(),
        Some("secret")
    );
    assert_eq!(services.clock().now_unix_ms(), 42);
    assert!(services.event_sink().is_some());
    assert!(services.extension_host_factory().is_some());
    let injected = services.injected_summarizer().expect("injected summarizer");
    assert!(Arc::ptr_eq(&injected, &summarizer));

    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(Vec::new()));
    let config = loom_runtime::RuntimeConfig {
        provider: Some("openai".into()),
        ..Default::default()
    };
    let catalog = services.build_model_catalog(&config);
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("M", "P", "B"),
        "unused",
        &no_env,
    )
    .unwrap();
    let used = services.summarizer(provider, &resolved, None, None);
    assert!(Arc::ptr_eq(&used, &summarizer));

    // An explicitly injected blob store is shared for child workspaces.
    let child = dir.path().join("child");
    let child_artifact = services
        .blob_store_for_workspace(&child)
        .put(b"x".to_vec())
        .await
        .unwrap();
    assert_eq!(
        child_artifact.sha256.as_deref(),
        Some(loom_artifacts::sha256_hex(b"x").as_str())
    );
}

#[test]
fn services_extension_host_can_be_disabled_explicitly() {
    let dir = tempdir().unwrap();
    let factory: Arc<dyn ExtensionHostFactory> = Arc::new(UnusedExtensionFactory);
    let options = SessionOptions::new()
        .with_extension_host_factory(factory)
        .without_extensions();
    let services = SessionServices::new(SessionPaths::new(dir.path(), "s"), options);
    assert!(services.extension_host_factory().is_none());

    let options = SessionOptions::new().with_extension_host(None);
    let services = SessionServices::new(SessionPaths::new(dir.path(), "s"), options);
    assert!(services.extension_host_factory().is_none());
}
