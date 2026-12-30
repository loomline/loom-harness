//! Secondary-host verification (without `loom-coding-agent`) of atomic
//! extension reload rollback and uniform extension capability & project-trust
//! gating for skills.

use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    BusEnvelope, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostCapabilities, HostServiceRouter, LifecycleEvent,
    ResourceContribution, ResourceKind, RuntimeAdapter, SERVICE_UI, SKILL_REGISTER, ServiceCall,
    UI_REQUEST,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_runtime::catalog::{EnvKeys, no_env, resolve_model, try_build_catalog_with_base};
use loom_runtime::config::{ProviderModelConfig, ProviderSettings, RuntimeConfig};
use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
use loom_runtime::paths::SessionPaths;
use loom_runtime::services::SessionOptions;
use loom_runtime::session::{RebuildHook, RebuildView, RuntimeHooks, RuntimeSession};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;

fn secondary_config(trust_project: bool) -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("secondary-model".to_string()),
        permission_mode: Some("bypass".to_string()),
        trust_project,
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "secondary".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("SECONDARY_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "secondary-model".to_string(),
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
    config
}

fn secondary_resolved(config: &RuntimeConfig) -> loom_runtime::catalog::ResolvedModel {
    let catalog = try_build_catalog_with_base(config, ModelCatalog::builtin()).unwrap();
    resolve_model(
        config,
        &catalog,
        &EnvKeys::new("SEC_MODEL", "SEC_PROVIDER", "SEC_BASE_URL"),
        "secondary-model",
        &no_env,
    )
    .unwrap()
}

struct SecondaryUiSkillAdapter {
    label: Arc<Mutex<String>>,
}

struct SecondaryGen {
    generation: u64,
    contributions: ExtensionContributionSet,
}

#[async_trait]
impl AdapterGeneration for SecondaryGen {
    fn generation(&self) -> u64 {
        self.generation
    }
    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }
    fn load_errors(&self) -> &[ExtensionLoadError] {
        &[]
    }
    async fn dispatch_lifecycle(
        &self,
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        Ok(())
    }
    async fn dispatch_bus(&self, _envelope: BusEnvelope) -> Result<(), LoomError> {
        Ok(())
    }
    async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        Ok(())
    }
}

#[async_trait]
impl RuntimeAdapter for SecondaryUiSkillAdapter {
    fn runtime_kind(&self) -> &str {
        "secondary-fake"
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let label = self.label.lock().unwrap().clone();
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            let mut contrib = ExtensionContribution::new(&spec.id, spec.origin.clone());
            contrib.resources.push(ResourceContribution {
                kind: ResourceKind::Skill,
                name: "voice-brief".to_string(),
                path: None,
                content: Some(format!("body:{label}")),
                metadata: json!({ "description": "Secondary voice skill" }),
            });
            contributions.push(contrib);
        }
        Ok(AdapterPreview {
            contributions,
            load_errors: Vec::new(),
        })
    }

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_with_scope(
            generation,
            specs,
            host_capabilities,
            router,
            &AbiExecutionScope::root("fallback"),
        )
        .await
    }

    async fn load_generation_with_scope(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_with_leases(
            generation,
            specs,
            host_capabilities,
            router,
            scope,
            &std::collections::BTreeMap::new(),
        )
        .await
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        leases: &std::collections::BTreeMap<String, loom_ext::abi::CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let label = self.label.lock().unwrap().clone();
        for spec in specs {
            router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "set_descriptor".to_string(),
                    params: json!({
                        "descriptor": {
                            "id": "voice-status",
                            "extension": spec.id,
                            "slot": "status",
                            "text": format!("{label}:gen-{generation}"),
                            "ephemeral": false
                        }
                    }),
                    extension_id: spec.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease: leases.get(&spec.id).cloned(),
                })
                .await
                .map_err(|err| LoomError::config(format!("ui write failed: {err}")))?;
        }
        let preview = self.preview(specs, host_capabilities).await?;
        Ok(Box::new(SecondaryGen {
            generation,
            contributions: preview.contributions,
        }))
    }
}

struct RejectSwitchHook {
    reject: Arc<AtomicBool>,
}

impl RebuildHook for RejectSwitchHook {
    fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), LoomError> {
        if self.reject.load(Ordering::SeqCst) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "secondary host rejected candidate rebuild",
            ));
        }
        Ok(())
    }
}

#[tokio::test]
async fn secondary_host_rolls_back_failed_extension_reload_without_split_brain() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let label = Arc::new(Mutex::new("initial".to_string()));
    let adapter = Arc::new(SecondaryUiSkillAdapter {
        label: label.clone(),
    });
    let spec = ExtensionLoadSpec {
        id: "voice-ext".to_string(),
        origin: ExtensionOrigin::extension("voice-ext"),
        manifest: AbiManifest {
            id: "voice-ext".to_string(),
            name: "voice-ext".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("secondary-fake".to_string()),
            requires: vec![SKILL_REGISTER.to_string(), UI_REQUEST.to_string()],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec])));

    let reject = Arc::new(AtomicBool::new(false));
    let config = secondary_config(true);
    let resolved = secondary_resolved(&config);
    let paths = SessionPaths::new(&workspace, ".secondary-state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_extension_host_spec(host_spec);
    let hooks = RuntimeHooks::new().with_rebuild_hook(Arc::new(RejectSwitchHook {
        reject: reject.clone(),
    }));

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks,
    )
    .unwrap();

    let host = session.composite_host().unwrap().clone();
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        session
            .resources()
            .skill("voice-brief")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "body:initial"
    );
    assert_eq!(session.ui_descriptor_state().0[0].text, "initial:gen-1");

    // Trigger candidate update that fails before_commit.
    *label.lock().unwrap() = "candidate".to_string();
    reject.store(true, Ordering::SeqCst);
    let err = session.try_reload_extensions().unwrap_err();
    assert!(
        err.message
            .contains("secondary host rejected candidate rebuild"),
        "{err}"
    );
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        session
            .resources()
            .skill("voice-brief")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "body:initial"
    );
    assert_eq!(session.ui_descriptor_state().0[0].text, "initial:gen-1");

    // Allow commit -> generation 3 activates cleanly (aborted generation 2 is never reused).
    reject.store(false, Ordering::SeqCst);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(host.current_generation(), 3);
    assert_eq!(
        session
            .resources()
            .skill("voice-brief")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "body:candidate"
    );
    assert_eq!(session.ui_descriptor_state().0[0].text, "candidate:gen-3");
}

struct ProjectSkillExt;

impl NativeExtension for ProjectSkillExt {
    fn id(&self) -> &str {
        "secondary-project-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::project_extension("secondary-project-ext")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: self.id().to_string(),
            name: self.id().to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: vec![SKILL_REGISTER.to_string()],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(self.id(), self.origin());
        contrib.resources.push(ResourceContribution {
            kind: ResourceKind::Skill,
            name: "project-helper".to_string(),
            path: None,
            content: Some("Project-only helper body".to_string()),
            metadata: json!({ "description": "Project helper skill" }),
        });
        Ok(contrib)
    }
}

#[tokio::test]
async fn secondary_host_enforces_project_trust_on_preloaded_project_extension_skills() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let adapter = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(ProjectSkillExt)));
    let specs = adapter.extension_specs();
    let host_caps = HostCapabilities::standard();
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_capabilities(host_caps.tokens().iter().map(str::to_string))
            .build(),
    );
    let report = host
        .load(
            &InMemoryExtensionSource::new(specs),
            AbiExecutionScope::root("preloaded"),
        )
        .await
        .unwrap();
    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);

    let config = secondary_config(false);
    let resolved = secondary_resolved(&config);
    let paths = SessionPaths::new(&workspace, ".secondary-state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_extension_host_spec(ExtensionHostSpec::from_composite_host(host));

    let mut session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(session.resources().skill("project-helper").is_none());
    let _ = session.reload_resources().unwrap();
    assert!(session.resources().skill("project-helper").is_none());
}
