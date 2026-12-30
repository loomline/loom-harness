use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::SessionBackend;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AbiResourceDiscoveryHook, AdapterGeneration,
    AdapterPreview, BusEnvelope, ExtensionContribution, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostCapabilities,
    HostServiceRouter, LifecycleEvent, ResourceContribution, ResourceKind, RuntimeAdapter,
    SERVICE_UI, SKILL_REGISTER, ServiceCall, UI_REQUEST,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_resources::ResourceDiagnosticCode;
use loom_runtime::catalog::{EnvKeys, no_env, resolve_model, try_build_catalog_with_base};
use loom_runtime::config::{ProviderModelConfig, ProviderSettings, RuntimeConfig};
use loom_runtime::extensions::{
    ExtensionHostSpec, ExtensionSourceContext, ExtensionSourceOutput, InMemoryRuntimeSource,
    RuntimeExtensionSource,
};
use loom_runtime::paths::SessionPaths;
use loom_runtime::services::SessionOptions;
use loom_runtime::session::{
    ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, RebuildView, RuntimeHooks,
    RuntimeSession,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use loom_ui_contract::{UiDescriptor, UiSlot};
use serde_json::{Value, json};
use tempfile::TempDir;

struct TestEnv {
    _dir: TempDir,
    workspace: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    store: Arc<MemorySessionStore>,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("config");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        Self {
            _dir: dir,
            workspace,
            config_dir,
            store: Arc::new(MemorySessionStore::new()),
        }
    }

    fn paths(&self) -> SessionPaths {
        SessionPaths::new(&self.workspace, ".host-state").with_config_dir(&self.config_dir)
    }

    fn options(&self) -> SessionOptions {
        let keys = MemoryApiKeyStore::new();
        keys.insert("TEST_KEY", "test-secret");
        SessionOptions::new()
            .with_session_store(Arc::clone(&self.store) as Arc<dyn loom_session::SessionStore>)
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(keys))
    }

    fn config(&self, trust_project: bool) -> RuntimeConfig {
        let mut config = RuntimeConfig {
            model: Some("test-model".to_string()),
            permission_mode: Some("bypass".to_string()),
            trust_project,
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
        config
    }

    fn resolved(&self, config: &RuntimeConfig) -> loom_runtime::catalog::ResolvedModel {
        let catalog = try_build_catalog_with_base(config, ModelCatalog::builtin()).unwrap();
        resolve_model(
            config,
            &catalog,
            &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
            "test-model",
            &no_env,
        )
        .unwrap()
    }
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    let skill_dir = dir.join(name);
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
}

#[derive(Clone)]
struct StagedVersion {
    skill_body: String,
    subagent_name: String,
    ui_text: String,
}

struct ReloadTestAdapter {
    version: Arc<Mutex<StagedVersion>>,
    shutdowns: Arc<AtomicUsize>,
    preview_calls: Arc<AtomicUsize>,
}

struct ReloadTestGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    shutdowns: Arc<AtomicUsize>,
}

#[async_trait]
impl AdapterGeneration for ReloadTestGeneration {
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
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl ReloadTestAdapter {
    fn build_contribution(&self, spec: &ExtensionLoadSpec) -> ExtensionContribution {
        let v = self.version.lock().unwrap().clone();
        let mut contrib = ExtensionContribution::new(&spec.id, spec.origin.clone());
        contrib.resources.push(ResourceContribution {
            kind: ResourceKind::Skill,
            name: "ext-alpha".to_string(),
            path: None,
            content: Some(v.skill_body),
            metadata: json!({ "description": "Reload test skill" }),
        });
        contrib.subagents.push(json!({
            "name": v.subagent_name,
            "description": "Reload test subagent",
            "prompt": "Help"
        }));
        contrib
    }
}

#[async_trait]
impl RuntimeAdapter for ReloadTestAdapter {
    fn runtime_kind(&self) -> &str {
        "fake-atomic"
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        self.preview_calls.fetch_add(1, Ordering::SeqCst);
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            contributions.push(self.build_contribution(spec));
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
        let empty = std::collections::BTreeMap::new();
        self.load_generation_with_leases(
            generation,
            specs,
            host_capabilities,
            router,
            scope,
            &empty,
        )
        .await
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        leases: &std::collections::BTreeMap<String, loom_ext::abi::CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let v = self.version.lock().unwrap().clone();
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            let lease = leases.get(&spec.id).cloned();
            let descriptor = UiDescriptor {
                id: "status-bar".to_string(),
                extension: spec.id.clone(),
                slot: UiSlot::Status,
                text: format!("{}:gen-{generation}", v.ui_text),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            };
            router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "set_descriptor".to_string(),
                    params: json!({ "descriptor": descriptor }),
                    extension_id: spec.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease: lease.clone(),
                })
                .await
                .map_err(|err| LoomError::config(format!("ui write failed: {err}")))?;
            let resource = loom_ui_contract::UiResourceDeclaration {
                uri: format!("ui://{}/gen-{generation}", spec.id),
                extension: spec.id.clone(),
                title: Some(format!("gen-{generation}")),
                fallback_text: format!("resource gen {generation}"),
                structured_content: None,
                csp: loom_ui_contract::UiCspPolicy::default(),
                permissions: Vec::new(),
            };
            router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "declare_resource".to_string(),
                    params: json!({ "declaration": resource }),
                    extension_id: spec.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease,
                })
                .await
                .map_err(|err| LoomError::config(format!("ui resource write failed: {err}")))?;
            contributions.push(self.build_contribution(spec));
        }
        Ok(Box::new(ReloadTestGeneration {
            generation,
            contributions,
            shutdowns: self.shutdowns.clone(),
        }))
    }
}

struct ToggleValidator {
    reject_message: Arc<Mutex<Option<String>>>,
}

impl ModelConfigValidator for ToggleValidator {
    fn validate(
        &self,
        _config: &RuntimeConfig,
        _catalog: &ModelCatalog,
        _resolved: &loom_runtime::catalog::ResolvedModel,
    ) -> Result<(), LoomError> {
        if let Some(msg) = self.reject_message.lock().unwrap().clone() {
            return Err(LoomError::new(ErrorKind::InvalidRequest, msg));
        }
        Ok(())
    }
}

struct TrackingLoadPolicy {
    fingerprint: Arc<Mutex<Option<u64>>>,
    committed_count: Arc<AtomicUsize>,
    reselect: Arc<AtomicBool>,
}

impl ExtensionLoadPolicy for TrackingLoadPolicy {
    fn source_fingerprint(&self) -> Option<u64> {
        *self.fingerprint.lock().unwrap()
    }

    fn on_reloaded(
        &self,
        _contributions: Option<&ExtensionContributionSet>,
    ) -> Result<bool, LoomError> {
        Ok(self.reselect.load(Ordering::SeqCst))
    }

    fn on_committed(&self, _contributions: Option<&ExtensionContributionSet>) {
        self.committed_count.fetch_add(1, Ordering::SeqCst);
    }
}

struct CandidateInspectingRebuildHook {
    reject_message: Arc<Mutex<Option<String>>>,
    observed_candidate_skill_bodies: Arc<Mutex<Vec<String>>>,
}

impl RebuildHook for CandidateInspectingRebuildHook {
    fn before_commit(&self, view: &RebuildView<'_>) -> Result<(), LoomError> {
        if let Some(contribs) = view.extension_contributions {
            for res in contribs.resources() {
                if let Some(body) = &res.content {
                    self.observed_candidate_skill_bodies
                        .lock()
                        .unwrap()
                        .push(body.clone());
                }
            }
        }
        if let Some(msg) = self.reject_message.lock().unwrap().clone() {
            return Err(LoomError::new(ErrorKind::InvalidRequest, msg));
        }
        Ok(())
    }
}

struct AcceptingResourceBroker {
    declared: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl loom_app_server::ExtensionUiBroker for AcceptingResourceBroker {
    async fn show(
        &self,
        _request: loom_app_server::ExtensionUiRequest,
    ) -> Result<loom_app_server::ExtensionUiHandle, LoomError> {
        Err(LoomError::config("unused"))
    }
    async fn update(
        &self,
        _handle: &loom_app_server::ExtensionUiHandle,
        _document: loom_ui_contract::UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }
    async fn close(
        &self,
        _handle: &loom_app_server::ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }
    async fn wait(
        &self,
        _handle: &loom_app_server::ExtensionUiHandle,
    ) -> Result<loom_ui_contract::ExtensionUiResponse, LoomError> {
        Err(LoomError::config("unused"))
    }
    async fn declare_ui_resource(
        &self,
        declaration: loom_ui_contract::UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        self.declared.lock().unwrap().push(declaration.uri);
        Ok(())
    }
    async fn withdraw_ui_resource(&self, _uri: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

#[tokio::test]
async fn failed_extension_reload_preserves_host_generation_capabilities_resources_subagents_and_ui()
{
    let env = TestEnv::new();
    let version = Arc::new(Mutex::new(StagedVersion {
        skill_body: "initial-body".to_string(),
        subagent_name: "agent-initial".to_string(),
        ui_text: "live-initial".to_string(),
    }));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let preview_calls = Arc::new(AtomicUsize::new(0));
    let adapter = Arc::new(ReloadTestAdapter {
        version: version.clone(),
        shutdowns: shutdowns.clone(),
        preview_calls: preview_calls.clone(),
    });
    let spec = ExtensionLoadSpec {
        id: "atomic-ext".to_string(),
        origin: ExtensionOrigin::extension("atomic-ext"),
        manifest: AbiManifest {
            id: "atomic-ext".to_string(),
            name: "atomic-ext".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("fake-atomic".to_string()),
            requires: vec![
                SKILL_REGISTER.to_string(),
                loom_ext::abi::SUBAGENT_REGISTER.to_string(),
                UI_REQUEST.to_string(),
                loom_ext::abi::UI_RESOURCE.to_string(),
            ],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };
    let host_spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(vec![spec])));

    let validator_err = Arc::new(Mutex::new(None::<String>));
    let provider_policy_err = Arc::new(Mutex::new(None::<String>));
    let rebuild_err = Arc::new(Mutex::new(None::<String>));
    let observed_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let fingerprint = Arc::new(Mutex::new(Some(1u64)));
    let committed_count = Arc::new(AtomicUsize::new(0));
    let reselect = Arc::new(AtomicBool::new(false));

    let provider_err_clone = provider_policy_err.clone();
    let hooks = RuntimeHooks::new()
        .with_model_config_validator(Arc::new(ToggleValidator {
            reject_message: validator_err.clone(),
        }))
        .with_provider_policy(Arc::new(move |_resolved| {
            if let Some(msg) = provider_err_clone.lock().unwrap().clone() {
                return Err(LoomError::new(ErrorKind::InvalidRequest, msg));
            }
            Ok(())
        }))
        .with_extension_load_policy(Arc::new(TrackingLoadPolicy {
            fingerprint: fingerprint.clone(),
            committed_count: committed_count.clone(),
            reselect: reselect.clone(),
        }))
        .with_rebuild_hook(Arc::new(CandidateInspectingRebuildHook {
            reject_message: rebuild_err.clone(),
            observed_candidate_skill_bodies: observed_bodies.clone(),
        }));

    let config = env.config(true);
    let resolved = env.resolved(&config);
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        env.options().with_extension_host_spec(host_spec),
        hooks,
    )
    .unwrap();

    let declared_ui_resources = Arc::new(Mutex::new(Vec::<String>::new()));
    session.set_extension_ui_broker(Some(Arc::new(AcceptingResourceBroker {
        declared: declared_ui_resources.clone(),
    })));
    let host = session.composite_host().unwrap().clone();
    assert_eq!(host.current_generation(), 1);
    assert!(!host.host_capabilities().contains("skill:disk-next"));
    assert_eq!(
        session
            .resources()
            .skill("ext-alpha")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "initial-body"
    );
    assert_eq!(session.package_subagents()[0].name, "agent-initial");
    assert_eq!(
        session.ui_descriptor_state().0[0].text,
        "live-initial:gen-1"
    );
    assert_eq!(committed_count.load(Ordering::SeqCst), 0);

    // Prepare candidate inputs: new disk skill (changes candidate host capabilities) + updated extension.
    write_skill(
        &env.config_dir.join("skills"),
        "disk-next",
        "Second generation disk skill",
        "disk next body",
    );
    *version.lock().unwrap() = StagedVersion {
        skill_body: "candidate-body".to_string(),
        subagent_name: "agent-next".to_string(),
        ui_text: "live-next".to_string(),
    };
    *fingerprint.lock().unwrap() = Some(2);

    // 1. Failing model_config_validator leaves everything at gen 1.
    *validator_err.lock().unwrap() = Some("validator rejected candidate".to_string());
    let err = session.try_reload_extensions().unwrap_err();
    assert!(
        err.message.contains("validator rejected candidate"),
        "{err}"
    );
    assert_eq!(host.current_generation(), 1);
    assert!(!host.host_capabilities().contains("skill:disk-next"));
    assert!(session.resources().skill("disk-next").is_none());
    assert_eq!(
        session
            .resources()
            .skill("ext-alpha")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "initial-body"
    );
    assert_eq!(session.package_subagents()[0].name, "agent-initial");
    assert_eq!(
        session.ui_descriptor_state().0[0].text,
        "live-initial:gen-1"
    );
    assert_eq!(committed_count.load(Ordering::SeqCst), 0);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);

    // 2. Failing select_provider (provider_policy) leaves everything at gen 1.
    *validator_err.lock().unwrap() = None;
    reselect.store(true, Ordering::SeqCst);
    *provider_policy_err.lock().unwrap() = Some("provider policy rejected candidate".to_string());
    let err = session.try_reload_extensions().unwrap_err();
    assert!(
        err.message.contains("provider policy rejected candidate"),
        "{err}"
    );
    assert_eq!(host.current_generation(), 1);
    assert!(!host.host_capabilities().contains("skill:disk-next"));
    assert!(session.resources().skill("disk-next").is_none());
    assert_eq!(session.package_subagents()[0].name, "agent-initial");
    assert_eq!(
        session.ui_descriptor_state().0[0].text,
        "live-initial:gen-1"
    );
    assert_eq!(committed_count.load(Ordering::SeqCst), 0);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 2);

    // 3. Failing RebuildHook::before_commit sees candidate gen 2 contributions and rolls back cleanly.
    *provider_policy_err.lock().unwrap() = None;
    observed_bodies.lock().unwrap().clear();
    *rebuild_err.lock().unwrap() = Some("before_commit rejected candidate".to_string());
    let err = session.try_reload_extensions().unwrap_err();
    assert!(
        err.message.contains("before_commit rejected candidate"),
        "{err}"
    );
    assert_eq!(
        observed_bodies.lock().unwrap().as_slice(),
        &["candidate-body".to_string()],
        "before_commit must inspect candidate generation contributions"
    );
    assert_eq!(host.current_generation(), 1);
    assert!(!host.host_capabilities().contains("skill:disk-next"));
    assert!(session.resources().skill("disk-next").is_none());
    assert_eq!(session.package_subagents()[0].name, "agent-initial");
    assert_eq!(
        session.ui_descriptor_state().0[0].text,
        "live-initial:gen-1"
    );
    assert_eq!(committed_count.load(Ordering::SeqCst), 0);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 3);

    // 4. App-server SessionBackend::try_reload_extensions surfaces the error rather than Ok(false).
    let mut backend = loom_runtime::RuntimeSessionBackend::new(session);
    let err = backend.try_reload_extensions().unwrap_err();
    assert!(
        err.message.contains("before_commit rejected candidate"),
        "{err}"
    );
    let mut session = backend.into_session();

    // 5. Clear failure -> commit succeeds atomically without redundant preview.
    // Four prior rejected reloads consumed generations 2..=5 and never leaked staged ui:// resources to the broker.
    assert!(declared_ui_resources.lock().unwrap().is_empty());
    *rebuild_err.lock().unwrap() = None;
    let previews_before = preview_calls.load(Ordering::SeqCst);
    assert!(session.try_reload_extensions().unwrap());
    assert_eq!(preview_calls.load(Ordering::SeqCst), previews_before);
    assert_eq!(host.current_generation(), 6);
    assert!(host.host_capabilities().contains("skill:disk-next"));
    assert!(session.resources().skill("disk-next").is_some());
    assert_eq!(
        session
            .resources()
            .skill("ext-alpha")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "candidate-body"
    );
    assert_eq!(session.package_subagents()[0].name, "agent-next");
    assert_eq!(session.ui_descriptor_state().0[0].text, "live-next:gen-6");
    assert_eq!(committed_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        declared_ui_resources.lock().unwrap().as_slice(),
        &["ui://atomic-ext/gen-6".to_string()]
    );

    let backend = loom_runtime::RuntimeSessionBackend::new(session);
    let backend_resources = backend.ui_resources();
    assert_eq!(backend_resources.len(), 1);
    assert_eq!(backend_resources[0].uri, "ui://atomic-ext/gen-6");
}

struct HookReturningSkill {
    skill_name: String,
}

#[async_trait]
impl AbiResourceDiscoveryHook for HookReturningSkill {
    async fn discover(
        &self,
        _context: Value,
        _scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        Ok(json!({
            "skills": [{
                "name": self.skill_name,
                "description": "Skill returned by discovery hook",
                "body": "Hook skill body"
            }]
        }))
    }
}

struct ConfigurableNativeExt {
    id: String,
    origin: ExtensionOrigin,
    requires: Vec<String>,
    static_skill: Option<String>,
    hook_skill: Option<String>,
}

impl NativeExtension for ConfigurableNativeExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        self.origin.clone()
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: self.id.clone(),
            name: self.id.clone(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: self.requires.clone(),
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(&self.id, self.origin.clone());
        if let Some(name) = &self.static_skill {
            contrib.resources.push(ResourceContribution {
                kind: ResourceKind::Skill,
                name: name.clone(),
                path: None,
                content: Some("Static skill body".to_string()),
                metadata: json!({ "description": "Static skill description" }),
            });
        }
        if let Some(name) = &self.hook_skill {
            contrib
                .resource_discovery_hooks
                .push(Arc::new(HookReturningSkill {
                    skill_name: name.clone(),
                }));
        }
        Ok(contrib)
    }
}

/// Custom adapter that intentionally skips adapter-side resource capability
/// checks so tests prove `loom-runtime` enforces capability gating uniformly.
struct UncheckedSkillAdapter;

struct StaticGen {
    generation: u64,
    contributions: ExtensionContributionSet,
}

#[async_trait]
impl AdapterGeneration for StaticGen {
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
impl RuntimeAdapter for UncheckedSkillAdapter {
    fn runtime_kind(&self) -> &str {
        "unchecked-custom"
    }
    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            let mut contrib = ExtensionContribution::new(&spec.id, spec.origin.clone());
            contrib.resources.push(ResourceContribution {
                kind: ResourceKind::Skill,
                name: "smuggled-skill".to_string(),
                path: None,
                content: Some("Should be blocked".to_string()),
                metadata: json!({ "description": "Smuggled via unchecked adapter" }),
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
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let preview = self.preview(specs, host_capabilities).await?;
        Ok(Box::new(StaticGen {
            generation,
            contributions: preview.contributions,
        }))
    }
}

struct CombinedSource {
    specs: Vec<ExtensionLoadSpec>,
}

#[async_trait]
impl RuntimeExtensionSource for CombinedSource {
    async fn discover(
        &self,
        _ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        Ok(ExtensionSourceOutput::new(self.specs.clone()))
    }
}

#[tokio::test]
async fn capability_gating_blocks_unauthorized_static_and_hook_skills_and_stamps_provider_id() {
    let env = TestEnv::new();
    let static_denied = Arc::new(ConfigurableNativeExt {
        id: "ext-static-denied".to_string(),
        origin: ExtensionOrigin::extension("ext-static-denied"),
        requires: vec![],
        static_skill: Some("denied-static".to_string()),
        hook_skill: None,
    });
    let hook_only_denied = Arc::new(ConfigurableNativeExt {
        id: "ext-hook-no-skill-cap".to_string(),
        origin: ExtensionOrigin::extension("ext-hook-no-skill-cap"),
        requires: vec![HOOK_REGISTER.to_string()],
        static_skill: None,
        hook_skill: Some("denied-hook-skill".to_string()),
    });
    let skill_only_allowed = Arc::new(ConfigurableNativeExt {
        id: "ext-skill-only".to_string(),
        origin: ExtensionOrigin::extension("ext-skill-only"),
        requires: vec![SKILL_REGISTER.to_string()],
        static_skill: Some("allowed-skill".to_string()),
        hook_skill: None,
    });
    let native_adapter = Arc::new(
        StaticRustAdapter::new()
            .with_extension(static_denied)
            .with_extension(hook_only_denied)
            .with_extension(skill_only_allowed),
    );
    let mut specs = native_adapter.extension_specs();
    specs.push(ExtensionLoadSpec {
        id: "ext-unchecked-no-cap".to_string(),
        origin: ExtensionOrigin::extension("ext-unchecked-no-cap"),
        manifest: AbiManifest {
            id: "ext-unchecked-no-cap".to_string(),
            name: "ext-unchecked-no-cap".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("unchecked-custom".to_string()),
            requires: vec![],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    });

    let host_spec = ExtensionHostSpec::new()
        .with_adapter(native_adapter)
        .with_adapter(Arc::new(UncheckedSkillAdapter))
        .with_source(Arc::new(CombinedSource { specs }));

    let config = env.config(true);
    let resolved = env.resolved(&config);
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options().with_extension_host_spec(host_spec),
        RuntimeHooks::new(),
    )
    .unwrap();

    assert!(session.resources().skill("denied-static").is_none());
    assert!(session.resources().skill("denied-hook-skill").is_none());
    assert!(session.resources().skill("smuggled-skill").is_none());
    let allowed = session
        .resources()
        .skill("allowed-skill")
        .expect("extension with skill:register alone must succeed");
    assert_eq!(
        allowed.origin.provider_id.as_deref(),
        Some("ext-skill-only")
    );

    let diagnostics = session.resource_diagnostics();
    assert!(
        diagnostics.iter().any(
            |d| d.message.contains("denied-hook-skill") && d.message.contains("skill:register")
        ),
        "expected warning diagnostic for hook skill without capability: {diagnostics:?}"
    );
    let load_errors = session.composite_host().unwrap().load_errors();
    assert!(
        load_errors.iter().any(|e| {
            e.extension_id == "ext-unchecked-no-cap" && e.message.contains("skill:register")
        }),
        "expected central host capability rejection for unchecked adapter skill without capability: {load_errors:?}"
    );

    // Standalone reload_resources preserves the exact same capability gating.
    let report = session.reload_resources().unwrap();
    assert!(session.resources().skill("denied-hook-skill").is_none());
    assert!(session.resources().skill("smuggled-skill").is_none());
    assert_eq!(
        session
            .resources()
            .skill("allowed-skill")
            .unwrap()
            .origin
            .provider_id
            .as_deref(),
        Some("ext-skill-only")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.message.contains("denied-hook-skill"))
    );
}

#[tokio::test]
async fn untrusted_project_extension_contributions_are_rejected_until_project_is_trusted() {
    let build_preloaded_host = || async {
        let proj_ext = Arc::new(ConfigurableNativeExt {
            id: "proj-ext".to_string(),
            origin: ExtensionOrigin::project_extension("proj-ext"),
            requires: vec![SKILL_REGISTER.to_string(), HOOK_REGISTER.to_string()],
            static_skill: Some("proj-static-skill".to_string()),
            hook_skill: Some("proj-hook-skill".to_string()),
        });
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(proj_ext));
        let specs = adapter.extension_specs();
        let host_caps = HostCapabilities::standard();
        let host = Arc::new(
            CompositeExtensionHost::builder()
                .with_adapter(adapter)
                .with_capabilities(host_caps.tokens().iter().map(str::to_string))
                .build(),
        );
        let source = InMemoryExtensionSource::new(specs);
        let report = host
            .load(&source, AbiExecutionScope::root("preloaded"))
            .await
            .unwrap();
        assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);
        host
    };

    // Untrusted workspace: project-scoped extension skills and hooks are rejected.
    let env_untrusted = TestEnv::new();
    let host_untrusted = build_preloaded_host().await;
    let config_untrusted = env_untrusted.config(false);
    let resolved_untrusted = env_untrusted.resolved(&config_untrusted);
    let session_untrusted = RuntimeSession::new(
        env_untrusted.paths(),
        config_untrusted,
        resolved_untrusted,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env_untrusted
            .options()
            .with_extension_host_spec(ExtensionHostSpec::from_composite_host(host_untrusted)),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(
        session_untrusted
            .resources()
            .skill("proj-static-skill")
            .is_none()
    );
    assert!(
        session_untrusted
            .resources()
            .skill("proj-hook-skill")
            .is_none()
    );
    assert!(
        session_untrusted
            .resource_diagnostics()
            .iter()
            .any(|d| d.code == ResourceDiagnosticCode::UntrustedSkipped
                && d.message.contains("proj-ext")),
        "{:?}",
        session_untrusted.resource_diagnostics()
    );

    // Trusted workspace: project-scoped extension skills and hooks load with provider_id stamped.
    let env_trusted = TestEnv::new();
    let host_trusted = build_preloaded_host().await;
    let config_trusted = env_trusted.config(true);
    let resolved_trusted = env_trusted.resolved(&config_trusted);
    let session_trusted = RuntimeSession::new(
        env_trusted.paths(),
        config_trusted,
        resolved_trusted,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env_trusted
            .options()
            .with_extension_host_spec(ExtensionHostSpec::from_composite_host(host_trusted)),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert_eq!(
        session_trusted
            .resources()
            .skill("proj-static-skill")
            .expect("trusted project static skill must load")
            .origin
            .provider_id
            .as_deref(),
        Some("proj-ext")
    );
    assert_eq!(
        session_trusted
            .resources()
            .skill("proj-hook-skill")
            .expect("trusted project hook skill must load")
            .origin
            .provider_id
            .as_deref(),
        Some("proj-ext")
    );
}
