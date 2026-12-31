use std::sync::{Arc, Mutex};

use loom_app_server::{ModelSwitchOutcome, SessionBackend};
use loom_core::{AgentEndReason, AgentEvent, AgentInput, ModelEvent};
use loom_layout::WorkspaceLayout;
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_resources::{CustomResource, ResourceLoader, ResourceSet, ResourceSource, Theme};
use loom_runtime::app_server::RuntimeSessionBackend;
use loom_runtime::catalog::{EnvKeys, no_env, resolve_model, try_build_catalog_with_base};
use loom_runtime::config::{ProviderModelConfig, ProviderSettings, RuntimeConfig};
use loom_runtime::paths::SessionPaths;
use loom_runtime::services::SessionOptions;
use loom_runtime::session::{RuntimeHooks, RuntimeSession};
use loom_session::SessionStore;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;
use tempfile::tempdir;

#[cfg(feature = "extensions")]
#[tokio::test]
async fn custom_resource_collected_when_resource_register_granted_and_dropped_when_denied() {
    use std::collections::BTreeMap;

    use loom_ext::abi::{
        ExtensionContribution, ExtensionContributionSet, ExtensionOrigin, RESOURCE_REGISTER,
        ResourceContribution, ResourceKind,
    };
    use loom_ext_host::GrantedCapabilities;
    use loom_runtime::extensions::{ResourceMergeOptions, merge_resources};

    let mut contribution =
        ExtensionContribution::new("ext-custom", ExtensionOrigin::extension("ext-custom"));
    contribution.resources.push(ResourceContribution {
        kind: ResourceKind::Custom("persona".to_string()),
        name: "analyst".to_string(),
        path: Some("ext/analyst.json".into()),
        content: Some("Analytical tone".to_string()),
        metadata: json!({"description": "Analyst persona", "tone": "direct"}),
    });
    let contributions = ExtensionContributionSet {
        entries: vec![contribution],
    };

    let mut granted = BTreeMap::new();
    granted.insert(
        "ext-custom".to_string(),
        GrantedCapabilities::from_iter([RESOURCE_REGISTER.to_string()]),
    );
    let merged_allowed = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(granted),
    )
    .await;
    let saved = merged_allowed
        .custom_resource("persona", "analyst")
        .expect("custom resource must be collected when resource:register is granted");
    assert_eq!(saved.description.as_deref(), Some("Analyst persona"));
    assert_eq!(saved.content.as_deref(), Some("Analytical tone"));
    assert_eq!(saved.metadata["tone"], "direct");
    assert_eq!(saved.path.to_string_lossy(), "ext-custom");

    let mut denied = BTreeMap::new();
    denied.insert("ext-custom".to_string(), GrantedCapabilities::default());
    let merged_denied = merge_resources(
        Some(&contributions),
        ResourceMergeOptions::default().with_extension_grants(denied),
    )
    .await;
    assert!(merged_denied.custom_resources("persona").is_empty());
    assert!(merged_denied.diagnostics.iter().any(|diag| {
        diag.message.contains(RESOURCE_REGISTER) && diag.message.contains("persona:analyst")
    }));
}

struct DynamicResourceLoader {
    set: Arc<Mutex<ResourceSet>>,
}

impl ResourceLoader for DynamicResourceLoader {
    fn load(&self, _layout: &WorkspaceLayout, _project_trusted: bool) -> ResourceSet {
        self.set.lock().unwrap().clone()
    }
}

fn two_model_config() -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("model-a".to_string()),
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
            models: vec![
                ProviderModelConfig {
                    id: "model-a".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: None,
                    reasoning: None,
                    prompt_caching: None,
                    supports_tool_call: None,
                    pricing: None,
                    ..Default::default()
                },
                ProviderModelConfig {
                    id: "model-b".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: None,
                    reasoning: None,
                    prompt_caching: None,
                    supports_tool_call: None,
                    pricing: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    config
}

fn build_session(
    loader: Option<Arc<dyn ResourceLoader>>,
    provider: Arc<ScriptedProvider>,
) -> (tempfile::TempDir, RuntimeSession) {
    let tmp = tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let config = two_model_config();
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
        "model-a",
        &no_env,
    )
    .unwrap();
    let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);
    let mut options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .without_extensions();
    if let Some(loader) = loader {
        options = options.with_resource_loader(loader);
    }
    let session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    (tmp, session)
}

#[test]
fn reload_resources_tracks_custom_resource_updates_and_backend_exposes_themes() {
    let initial = ResourceSet {
        themes: vec![Theme {
            name: "slate".to_string(),
            description: Some("Slate dark".to_string()),
            data: json!({"base": "dark", "accent": "#38bdf8"}),
            source: ResourceSource::User,
            path: "themes/slate.json".into(),
            filter_scope: None,
        }],
        ..ResourceSet::default()
    };
    let shared = Arc::new(Mutex::new(initial));
    let loader = Arc::new(DynamicResourceLoader {
        set: Arc::clone(&shared),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (_tmp, mut session) = build_session(Some(loader), provider);

    let initial_gen = session.reload_resources().unwrap().generation;

    {
        let mut next = shared.lock().unwrap();
        next.custom.insert(
            "widget".to_string(),
            vec![CustomResource {
                kind: "widget".to_string(),
                name: "timer".to_string(),
                description: None,
                content: Some("00:00".to_string()),
                metadata: json!({"unit": "s"}),
                source: ResourceSource::Extension,
                path: "ext/timer.json".into(),
                filter_scope: None,
            }],
        );
    }
    let report = session.reload_resources().unwrap();
    assert!(report.generation > initial_gen);
    assert!(
        session
            .resources()
            .custom_resource("widget", "timer")
            .is_some()
    );

    let backend = RuntimeSessionBackend::new(session);
    let themes = backend.themes();
    assert_eq!(themes.len(), 1);
    assert_eq!(themes[0].name, "slate");
    assert_eq!(themes[0].data["accent"], "#38bdf8");
}

#[tokio::test]
async fn runtime_session_backend_model_switch_handle_queues_and_applies_switch() {
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let (_tmp, session) = build_session(None, provider);
    let mut backend = RuntimeSessionBackend::new(session);

    let handle = backend
        .model_switch_handle()
        .expect("RuntimeSessionBackend must expose model_switch_handle");

    let err = handle
        .request_model_switch("nonexistent-model")
        .expect_err("unknown model must fail");
    assert_eq!(err.kind, loom_core::ErrorKind::InvalidRequest);

    let outcome = handle
        .request_model_switch("model-b")
        .expect("valid model switch must queue");
    assert_eq!(
        outcome,
        ModelSwitchOutcome::Queued {
            model: "model-b".to_string(),
            provider: Some("openai".to_string()),
        }
    );
    assert!(backend.session().model_switch_slot().is_pending());

    let mut seen: Vec<AgentEvent> = Vec::new();
    let end = backend
        .run_turn(
            AgentInput::text("hi"),
            loom_core::CancellationToken::new(),
            &mut |event| seen.push(event.clone()),
        )
        .await
        .expect("turn should complete");
    assert_eq!(end, AgentEndReason::Completed);
    assert!(!backend.session().model_switch_slot().is_pending());
    assert_eq!(backend.model().as_deref(), Some("model-b"));

    let stored = backend
        .store()
        .load(&backend.session_id())
        .expect("load session");
    let has_model_change = stored.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            loom_session::EntryKind::ModelChange { model, .. } if model == "model-b"
        )
    });
    assert!(
        has_model_change,
        "ModelChange entry for model-b must be recorded"
    );
}

#[derive(Clone)]
struct ModelRecordingProvider {
    seen_models: Arc<Mutex<Vec<String>>>,
}

impl loom_core::ModelProvider for ModelRecordingProvider {
    fn name(&self) -> &str {
        "model-recording"
    }

    fn stream(&self, request: loom_core::ModelRequest) -> loom_core::ModelStream {
        self.seen_models.lock().unwrap().push(request.model.clone());
        let model = request.model;
        Box::pin(futures::stream::iter(vec![ModelEvent::Message(
            loom_core::Message::assistant_text(format!("reply:{model}")),
        )]))
    }
}

fn build_session_with_provider(
    provider: Arc<dyn loom_core::ModelProvider>,
    store: Arc<MemorySessionStore>,
) -> (tempfile::TempDir, RuntimeSession) {
    let tmp = tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let config = two_model_config();
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
        "model-a",
        &no_env,
    )
    .unwrap();
    let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .without_extensions();
    let session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    (tmp, session)
}

#[tokio::test]
async fn mid_turn_model_switch_rebuilds_agent_for_next_turn_and_preserves_thinking() {
    let seen_models = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ModelRecordingProvider {
        seen_models: Arc::clone(&seen_models),
    });
    let store = Arc::new(MemorySessionStore::new());
    let (_tmp, mut session) = build_session_with_provider(provider, Arc::clone(&store));
    session.set_thinking_level("high").unwrap();
    let mut backend = RuntimeSessionBackend::new(session);
    let handle = backend.model_switch_handle().unwrap();

    handle.request_model_switch("model-b").unwrap();
    backend
        .run_turn(
            AgentInput::text("turn 1"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(backend.model().as_deref(), Some("model-b"));
    assert_eq!(backend.session().thinking_level(), Some("high"));

    backend
        .run_turn(
            AgentInput::text("turn 2"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let recorded = seen_models.lock().unwrap().clone();
    assert_eq!(recorded, vec!["model-b".to_string(), "model-b".to_string()]);
}

#[tokio::test]
async fn idle_switch_model_and_switch_session_clear_queued_switch_and_track_live_session() {
    let store = Arc::new(MemorySessionStore::new());
    let other_session_id = store.create().unwrap().id;
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let (_tmp, session) = build_session_with_provider(provider, Arc::clone(&store));
    let original_id = session.session_id().to_string();
    let mut backend = RuntimeSessionBackend::new(session);
    let handle = backend.model_switch_handle().unwrap();

    // Idle switch_model clears an unconsumed queued switch.
    handle.request_model_switch("model-b").unwrap();
    assert!(backend.session().model_switch_slot().is_pending());
    backend.session_mut().switch_model("model-a").unwrap();
    assert!(!backend.session().model_switch_slot().is_pending());

    // switch_session clears an unconsumed queued switch.
    handle.request_model_switch("model-b").unwrap();
    assert!(backend.session().model_switch_slot().is_pending());
    backend
        .session_mut()
        .switch_session(&other_session_id)
        .await
        .unwrap();
    assert!(!backend.session().model_switch_slot().is_pending());

    // Subsequent mid-turn switch persists ModelChange to the switched session id.
    handle.request_model_switch("model-b").unwrap();
    backend
        .run_turn(
            AgentInput::text("after switch"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();

    let new_loaded = store.load(&other_session_id).unwrap();
    assert!(new_loaded.entries.iter().any(|entry| matches!(
        &entry.kind,
        loom_session::EntryKind::ModelChange { model, .. } if model == "model-b"
    )));
    let old_loaded = store.load(&original_id).unwrap();
    assert!(!old_loaded.entries.iter().any(|entry| matches!(
        &entry.kind,
        loom_session::EntryKind::ModelChange { model, .. } if model == "model-b"
    )));
}

struct SelectionRecordingHook {
    model_triggers: Arc<Mutex<Vec<Option<String>>>>,
    thinking_triggers: Arc<Mutex<Vec<Option<String>>>>,
}

#[async_trait::async_trait]
impl loom_core::Hook for SelectionRecordingHook {
    fn has_model_selection_hook(&self, _thinking: bool) -> bool {
        true
    }

    async fn model_select(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        selection: &mut loom_core::ModelSelectionContext,
    ) -> Result<loom_core::ModelSelectionAction, loom_core::LoomError> {
        self.model_triggers
            .lock()
            .unwrap()
            .push(selection.trigger.clone());
        Ok(loom_core::ModelSelectionAction::Continue)
    }

    async fn thinking_select(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        selection: &mut loom_core::ModelSelectionContext,
    ) -> Result<loom_core::ModelSelectionAction, loom_core::LoomError> {
        self.thinking_triggers
            .lock()
            .unwrap()
            .push(selection.trigger.clone());
        let mut params = selection.params.clone();
        params.thinking = Some(loom_core::ThinkingConfig::from_level("high").unwrap());
        Ok(loom_core::ModelSelectionAction::Replace {
            provider: None,
            model: Some("model-b".to_string()),
            params: Some(params),
        })
    }
}

#[tokio::test]
async fn model_switch_handle_runs_model_and_thinking_selection_hooks() {
    let model_triggers = Arc::new(Mutex::new(Vec::new()));
    let thinking_triggers = Arc::new(Mutex::new(Vec::new()));
    let hook = Arc::new(SelectionRecordingHook {
        model_triggers: Arc::clone(&model_triggers),
        thinking_triggers: Arc::clone(&thinking_triggers),
    });

    let tmp = tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = two_model_config();
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
        "model-a",
        &no_env,
    )
    .unwrap();
    let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .without_extensions();
    let session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new().with_hook(hook),
    )
    .unwrap();
    let mut backend = RuntimeSessionBackend::new(session);
    let handle = backend.model_switch_handle().unwrap();
    model_triggers.lock().unwrap().clear();
    thinking_triggers.lock().unwrap().clear();

    let outcome = handle.request_model_switch("model-b").unwrap();
    assert_eq!(
        outcome,
        ModelSwitchOutcome::Queued {
            model: "model-b".to_string(),
            provider: Some("openai".to_string()),
        }
    );
    assert_eq!(
        *model_triggers.lock().unwrap(),
        vec![Some("switch_model".to_string())]
    );
    assert_eq!(
        *thinking_triggers.lock().unwrap(),
        vec![Some("switch_model".to_string())]
    );

    backend
        .run_turn(
            AgentInput::text("hi"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(backend.model().as_deref(), Some("model-b"));
    assert_eq!(
        backend.session().thinking_config(),
        Some(&loom_core::ThinkingConfig::from_level("high").unwrap())
    );
}

struct FailingModelChangeStore {
    inner: MemorySessionStore,
    fail_model_change: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionStore for FailingModelChangeStore {
    fn create(&self) -> Result<loom_session::Session, loom_core::LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<loom_session::Session, loom_core::LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<loom_session::SessionSummary>, loom_core::LoomError> {
        self.inner.list()
    }

    fn append(
        &self,
        id: &str,
        kind: loom_session::EntryKind,
    ) -> Result<loom_session::SessionEntry, loom_core::LoomError> {
        if self
            .fail_model_change
            .load(std::sync::atomic::Ordering::SeqCst)
            && matches!(kind, loom_session::EntryKind::ModelChange { .. })
        {
            return Err(loom_core::LoomError::session(
                "simulated model change persist failure",
            ));
        }
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &loom_session::EntryId,
        kind: loom_session::EntryKind,
    ) -> Result<loom_session::SessionEntry, loom_core::LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), loom_core::LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(
        &self,
        id: &str,
        entry_id: &loom_session::EntryId,
    ) -> Result<loom_session::Session, loom_core::LoomError> {
        self.inner.fork(id, entry_id)
    }
}

#[tokio::test]
async fn model_switch_does_not_commit_in_memory_when_store_append_fails() {
    let fail_model_change = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let store = Arc::new(FailingModelChangeStore {
        inner: MemorySessionStore::new(),
        fail_model_change: Arc::clone(&fail_model_change),
    });
    let seen_models = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ModelRecordingProvider {
        seen_models: Arc::clone(&seen_models),
    });

    let tmp = tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = two_model_config();
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
        "model-a",
        &no_env,
    )
    .unwrap();
    let paths = SessionPaths::new(&workspace, ".host-state").with_config_dir(&config_dir);
    let options = SessionOptions::new()
        .with_session_store(Arc::clone(&store) as Arc<dyn SessionStore>)
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .without_extensions();
    let session = RuntimeSession::new(
        paths,
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let mut backend = RuntimeSessionBackend::new(session);
    let handle = backend.model_switch_handle().unwrap();
    fail_model_change.store(true, std::sync::atomic::Ordering::SeqCst);

    handle.request_model_switch("model-b").unwrap();
    backend
        .run_turn(
            AgentInput::text("turn 1"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();

    assert_eq!(backend.model().as_deref(), Some("model-a"));
    let loaded = store.load(&backend.session_id()).unwrap();
    assert!(!loaded.entries.iter().any(|entry| matches!(
        &entry.kind,
        loom_session::EntryKind::ModelChange { model, .. } if model == "model-b"
    )));

    backend
        .run_turn(
            AgentInput::text("turn 2"),
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(backend.model().as_deref(), Some("model-a"));
    let recorded = seen_models.lock().unwrap().clone();
    assert_eq!(recorded.last().map(String::as_str), Some("model-a"));
}
