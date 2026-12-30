#![cfg(feature = "extensions")]

use std::fs;
use std::sync::Arc;

use loom_core::LoomError;
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HostServiceRouter, TOOL_REGISTER,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_runtime::catalog::{EnvKeys, no_env, resolve_model, try_build_catalog_with_base};
use loom_runtime::config::{ProviderModelConfig, ProviderSettings, RuntimeConfig};
use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
use loom_runtime::paths::SessionPaths;
use loom_runtime::services::SessionOptions;
use loom_runtime::session::{RuntimeHooks, RuntimeSession};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::Value;

struct EmptyNativeExt;

impl NativeExtension for EmptyNativeExt {
    fn id(&self) -> &str {
        "lease-probe"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("lease-probe")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "lease-probe".to_string(),
            name: "lease-probe".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: vec![TOOL_REGISTER.to_string()],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(self.id(), self.origin()))
    }
}

#[test]
fn repeated_agent_rebuilds_revoke_previous_scoped_leases() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config = RuntimeConfig {
        model: Some("test-model".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "openai".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("TEST_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "test-model".to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                supports_images: None,
                reasoning: None,
                prompt_caching: None,
                supports_tool_call: None,
                pricing: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
        "test-model",
        &no_env,
    )
    .unwrap();

    let ext = EmptyNativeExt;
    let spec = ExtensionLoadSpec {
        id: ext.id().to_string(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    };
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(ext)));
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec])));

    let keys = MemoryApiKeyStore::new();
    keys.insert("TEST_KEY", "test-secret");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(keys))
        .with_extension_host_spec(host_spec);
    let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let host = session.composite_host().unwrap().clone();
    session.rebuild_agent().unwrap();

    let baseline_leases = host.router().leases().len();
    for _ in 0..8 {
        session.rebuild_agent().unwrap();
        assert_eq!(
            host.router().leases().len(),
            baseline_leases,
            "rebuild_agent must revoke the previous rebuild's scoped leases"
        );
    }

    session.shutdown();
    assert!(
        host.router().leases().len() < baseline_leases,
        "shutdown must drop live scoped contribution leases"
    );
}
