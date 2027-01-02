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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_model_provider_retains_live_session_lease_across_switch_reload_and_rebuild() {
    use async_trait::async_trait;
    use futures::StreamExt;
    use loom_core::{
        CancellationToken, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream,
        PermissionMode,
    };
    use loom_ext::abi::{
        AbiExecutionScope, PROVIDER_REGISTER, ProviderContribution, ServiceCall, ServiceError,
        ServiceHandler,
    };
    use std::sync::Mutex;

    struct ProbeService {
        seen: Arc<Mutex<Vec<(u64, String)>>>,
    }

    #[async_trait]
    impl ServiceHandler for ProbeService {
        fn service_name(&self) -> &str {
            "provider_probe"
        }

        fn required_capability(&self, _method: &str) -> Option<&str> {
            Some("custom:provider_probe")
        }

        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            self.seen
                .lock()
                .unwrap()
                .push((call.generation, call.scope.session_id.clone()));
            Ok(serde_json::json!({ "ok": true }))
        }
    }

    struct LeasedProbeProvider {
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
        outcome: Arc<Mutex<Option<Result<Value, ServiceError>>>>,
    }

    impl ModelProvider for LeasedProbeProvider {
        fn name(&self) -> &str {
            "ext-prov"
        }

        fn stream(&self, _request: ModelRequest) -> ModelStream {
            let generation = self.generation;
            let router = Arc::clone(&self.router);
            let outcome = Arc::clone(&self.outcome);
            Box::pin(futures::stream::once(async move {
                let res = router
                    .invoke(ServiceCall::new(
                        "ext-prov-pkg",
                        generation,
                        AbiExecutionScope::root("ignored"),
                        CancellationToken::new(),
                        "provider_probe",
                        "ping",
                        Value::Null,
                    ))
                    .await;
                *outcome.lock().unwrap() = Some(res);
                ModelEvent::Message(Message::assistant_text("ok"))
            }))
        }
    }

    struct ProviderExt {
        outcome: Arc<Mutex<Option<Result<Value, ServiceError>>>>,
    }

    impl NativeExtension for ProviderExt {
        fn id(&self) -> &str {
            "ext-prov-pkg"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("ext-prov-pkg")
        }

        fn manifest(&self) -> AbiManifest {
            AbiManifest {
                id: "ext-prov-pkg".to_string(),
                name: "ext-prov-pkg".to_string(),
                version: "0.1.0".to_string(),
                api_version: ABI_API_VERSION,
                runtime: Some("native".to_string()),
                requires: vec![
                    PROVIDER_REGISTER.to_string(),
                    "custom:provider_probe".to_string(),
                ],
                ..AbiManifest::default()
            }
        }

        fn build_contributions(
            &self,
            router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            self.build_contributions_for(0, router)
        }

        fn build_contributions_for(
            &self,
            generation: u64,
            router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contribution = ExtensionContribution::new(self.id(), self.origin());
            contribution.providers.push(ProviderContribution::new(
                "ext-prov",
                Arc::new(LeasedProbeProvider {
                    generation,
                    router,
                    outcome: Arc::clone(&self.outcome),
                }),
            ));
            Ok(contribution)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let mut config = RuntimeConfig {
        model: Some("model-a".to_string()),
        provider: Some("ext-prov".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "ext-prov".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            base_url: Some("http://127.0.0.1:1/v1".to_string()),
            models: vec![
                ProviderModelConfig {
                    id: "model-a".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    ..Default::default()
                },
                ProviderModelConfig {
                    id: "model-b".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
        "model-a",
        &no_env,
    )
    .unwrap();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let outcome = Arc::new(Mutex::new(None));
    let ext = ProviderExt {
        outcome: Arc::clone(&outcome),
    };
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
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec])))
        .with_capability("custom:provider_probe")
        .with_service(Arc::new(ProbeService {
            seen: Arc::clone(&seen),
        }));

    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_extension_host_spec(host_spec);
    let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);

    let mut session =
        RuntimeSession::new(paths, config, resolved, None, options, RuntimeHooks::new()).unwrap();
    let session_id = session.session_id().to_string();

    async fn call_provider(
        session: &RuntimeSession,
        outcome: &Arc<Mutex<Option<Result<Value, ServiceError>>>>,
        phase: &str,
    ) {
        *outcome.lock().unwrap() = None;
        let provider = session.provider();
        let mut stream = provider.stream(ModelRequest {
            model: session.model_info().id.clone(),
            ..Default::default()
        });
        while stream.next().await.is_some() {}
        let res = outcome
            .lock()
            .unwrap()
            .take()
            .expect("provider stream must invoke probe service");
        assert!(res.is_ok(), "{phase}: host service call failed: {res:?}");
    }

    // 1. Initial creation.
    call_provider(&session, &outcome, "initial").await;
    // 2. After switch_model.
    session.switch_model("model-b").unwrap();
    call_provider(&session, &outcome, "after_switch_model").await;
    // 3. After reload_extensions.
    let reloaded = session.try_reload_extensions().unwrap();
    assert!(reloaded, "reload_extensions should load generation 2");
    call_provider(&session, &outcome, "after_reload_extensions").await;
    // 4. After subsequent rebuild_agent (via set_permission_mode).
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .unwrap();
    call_provider(&session, &outcome, "after_rebuild_agent").await;

    let recorded = seen.lock().unwrap().clone();
    assert_eq!(recorded.len(), 4);
    for (idx, (generation, seen_session)) in recorded.iter().enumerate() {
        assert_eq!(
            seen_session, &session_id,
            "call {idx} saw wrong session_id `{seen_session}` (expected `{session_id}`)"
        );
        if idx < 2 {
            assert_eq!(
                *generation, 1,
                "calls before reload must run on generation 1"
            );
        } else {
            assert_eq!(
                *generation, 2,
                "calls after reload must run on generation 2"
            );
        }
    }

    session.shutdown();
}
