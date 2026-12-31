//! Tests for [`UnconfiguredProvider`], opt-in zero-credential session startup,
//! and live configuration hot-apply via [`RuntimeSession::apply_runtime_config`].

use std::sync::Arc;

use futures::StreamExt;
use loom_core::{ErrorKind, ModelEvent, ModelProvider, ModelRequest};
use loom_providers::MemoryApiKeyStore;
use loom_runtime::{
    DEFAULT_UNCONFIGURED_MESSAGE, EnvKeys, ProviderSettings, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, UNCONFIGURED_PROVIDER_NAME, UnconfiguredProvider,
    build_catalog, is_missing_credentials_error, resolve_model,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::tempdir;

fn test_paths(dir: &tempfile::TempDir) -> SessionPaths {
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    SessionPaths::new(ws, ".state")
}

fn openai_config(model: &str) -> RuntimeConfig {
    RuntimeConfig {
        provider: Some("openai".to_string()),
        model: Some(model.to_string()),
        ..RuntimeConfig::default()
    }
}

fn resolve_for(config: &RuntimeConfig, default_model: &str) -> loom_runtime::ResolvedModel {
    let catalog = build_catalog(config);
    resolve_model(
        config,
        &catalog,
        &EnvKeys::new("TEST_MODEL", "TEST_PROVIDER", "TEST_BASE_URL"),
        default_model,
        &loom_runtime::no_env,
    )
    .unwrap()
}

#[tokio::test]
async fn unconfigured_provider_emits_non_retryable_auth_error() {
    let provider = UnconfiguredProvider::default();
    assert_eq!(provider.name(), UNCONFIGURED_PROVIDER_NAME);
    assert_eq!(provider.message(), DEFAULT_UNCONFIGURED_MESSAGE);

    let events: Vec<ModelEvent> = provider.stream(ModelRequest::default()).collect().await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Auth);
            assert!(!error.retryable);
            assert_eq!(error.message, DEFAULT_UNCONFIGURED_MESSAGE);
        }
        other => panic!("expected single Auth error, got {other:?}"),
    }

    let custom = UnconfiguredProvider::new("custom setup hint");
    let custom_events: Vec<ModelEvent> = custom.stream(ModelRequest::default()).collect().await;
    assert_eq!(custom_events.len(), 1);
    match &custom_events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Auth);
            assert_eq!(error.message, "custom setup hint");
        }
        other => panic!("expected single Auth error, got {other:?}"),
    }
}

#[test]
fn missing_credentials_classifier_excludes_non_auth_config_errors() {
    assert!(is_missing_credentials_error(&loom_core::LoomError::config(
        "OPENAI_API_KEY is not set or is empty"
    )));
    assert!(is_missing_credentials_error(&loom_core::LoomError::new(
        ErrorKind::Auth,
        "unauthorized"
    )));
    assert!(!is_missing_credentials_error(
        &loom_core::LoomError::config(
            "provider `custom` with kind `openai-compatible` requires `base_url`"
        )
    ));
    assert!(!is_missing_credentials_error(
        &loom_core::LoomError::config("unknown provider kind `bogus`")
    ));
}

#[test]
fn session_fails_fast_by_default_and_opts_into_unconfigured_provider() {
    let dir = tempdir().unwrap();
    let config = openai_config("gpt-4.1");
    let resolved = resolve_for(&config, "gpt-4.1");
    let empty_keys = Arc::new(MemoryApiKeyStore::new());

    let default_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::clone(&empty_keys) as Arc<dyn loom_providers::ApiKeyStore>)
        .without_extensions();
    let Err(err) = RuntimeSession::new(
        test_paths(&dir),
        config.clone(),
        resolved.clone(),
        None,
        default_options,
        RuntimeHooks::new(),
    ) else {
        panic!("default SessionOptions must fail fast on missing credentials");
    };
    assert!(is_missing_credentials_error(&err), "{err:?}");

    let opt_in_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(empty_keys as Arc<dyn loom_providers::ApiKeyStore>)
        .with_allow_unconfigured_provider(true)
        .with_unconfigured_provider_message("configure a provider first")
        .without_extensions();
    let session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        None,
        opt_in_options,
        RuntimeHooks::new(),
    )
    .expect("opt-in unconfigured session should start");
    assert_eq!(session.active_provider_name(), UNCONFIGURED_PROVIDER_NAME);
    assert_eq!(session.provider_name(), "openai");
}

#[test]
fn opt_in_unconfigured_does_not_swallow_invalid_provider_config() {
    let dir = tempdir().unwrap();
    let mut config = RuntimeConfig {
        provider: Some("custom".to_string()),
        model: Some("demo-model".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "custom".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            base_url: None,
            ..ProviderSettings::default()
        },
    );
    let resolved = resolve_for(&config, "demo-model");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let Err(err) = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        None,
        options,
        RuntimeHooks::new(),
    ) else {
        panic!("invalid openai-compatible provider without base_url must still fail");
    };
    assert!(
        err.message.contains("requires `base_url`"),
        "unexpected error: {err}"
    );
}

#[test]
fn apply_runtime_config_replaces_unconfigured_provider_and_rolls_back_on_error() {
    let dir = tempdir().unwrap();
    let keys = Arc::new(MemoryApiKeyStore::new());
    let initial_config = openai_config("gpt-4.1");
    let resolved = resolve_for(&initial_config, "gpt-4.1");
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::clone(&keys) as Arc<dyn loom_providers::ApiKeyStore>)
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        initial_config,
        resolved,
        None,
        options,
        RuntimeHooks::new(),
    )
    .expect("session starts unconfigured");
    assert_eq!(session.active_provider_name(), UNCONFIGURED_PROVIDER_NAME);

    // Invalid config rolls back cleanly without changing live session state.
    let mut bad_config = RuntimeConfig {
        provider: Some("custom".to_string()),
        model: Some("bad-model".to_string()),
        ..RuntimeConfig::default()
    };
    bad_config.providers.insert(
        "custom".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            base_url: None,
            ..ProviderSettings::default()
        },
    );
    assert!(session.apply_runtime_config(bad_config).is_err());
    assert_eq!(session.active_provider_name(), UNCONFIGURED_PROVIDER_NAME);
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.model(), "gpt-4.1");

    // Supplying a key in the live store and applying a custom provider replaces
    // UnconfiguredProvider immediately without recreating the session.
    keys.insert("CUSTOM_KEY", "sk-live-custom");
    let mut next_config = RuntimeConfig {
        provider: Some("custom".to_string()),
        model: Some("deepseek-chat".to_string()),
        ..RuntimeConfig::default()
    };
    next_config.providers.insert(
        "custom".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            base_url: Some("https://api.example.com/v1".to_string()),
            api_key_env: Some("CUSTOM_KEY".to_string()),
            ..ProviderSettings::default()
        },
    );
    session
        .apply_runtime_config(next_config)
        .expect("hot-apply should switch to configured provider");
    assert_eq!(session.active_provider_name(), "custom");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.model(), "deepseek-chat");
}

#[test]
fn has_provider_override_reports_explicit_override_state() {
    let dir = tempdir().unwrap();
    let config = openai_config("gpt-4.1");
    let resolved = resolve_for(&config, "gpt-4.1");

    let unconfigured = RuntimeSession::new(
        test_paths(&dir),
        config.clone(),
        resolved.clone(),
        None,
        SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
            .with_allow_unconfigured_provider(true)
            .without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(!unconfigured.has_provider_override());

    let overridden = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(loom_testing::ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(overridden.has_provider_override());
}

#[cfg(feature = "mcp")]
struct FailOnModelChangeStore {
    inner: Arc<MemorySessionStore>,
    fail_model_change: std::sync::atomic::AtomicBool,
}

#[cfg(feature = "mcp")]
impl loom_session::SessionStore for FailOnModelChangeStore {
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
            return Err(loom_core::LoomError::new(
                ErrorKind::Internal,
                "injected ModelChange append failure",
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
    fn delete(&self, id: &str) -> Result<(), loom_core::LoomError> {
        self.inner.delete(id)
    }
}

#[cfg(feature = "mcp")]
#[test]
fn apply_runtime_config_preserves_mcp_trust_and_permissions_on_store_failure() {
    let dir = tempdir().unwrap();
    let paths = test_paths(&dir);
    let mcp_dir = paths.workspace().join(".state");
    std::fs::create_dir_all(&mcp_dir).unwrap();
    std::fs::write(mcp_dir.join("mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

    let mut initial_config = openai_config("gpt-4.1");
    initial_config.trust_project = false;
    initial_config.permission_mode = Some("default".to_string());
    let resolved = resolve_for(&initial_config, "gpt-4.1");

    let store = Arc::new(FailOnModelChangeStore {
        inner: Arc::new(MemorySessionStore::new()),
        fail_model_change: std::sync::atomic::AtomicBool::new(false),
    });
    let mcp_cfg = loom_runtime::mcp::McpConfig::paths(None, Some(mcp_dir.join("mcp.json")), false);
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .with_mcp_config(mcp_cfg)
        .without_extensions();
    let mut session = RuntimeSession::new(
        paths,
        initial_config,
        resolved,
        None,
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    store
        .fail_model_change
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!session.mcp_manager().unwrap().project_trusted());
    assert_eq!(session.permission_mode().as_str(), "default");
    assert!(session.permission_rules().is_empty());

    let mut next_config = openai_config("gpt-4.1-mini");
    next_config.trust_project = true;
    next_config.permission_mode = Some("accept-edits".to_string());
    next_config
        .permissions
        .rules
        .push(loom_runtime::PermissionRuleConfig {
            action: "allow".to_string(),
            tool: "bash".to_string(),
            ..Default::default()
        });

    let err = session
        .apply_runtime_config(next_config.clone())
        .unwrap_err();
    assert!(err.message.contains("injected ModelChange"), "{err}");
    assert!(!session.config().trust_project);
    assert!(!session.mcp_manager().unwrap().project_trusted());
    assert_eq!(session.permission_mode().as_str(), "default");
    assert!(session.permission_rules().is_empty());

    // Once store succeeds, trust flip applies both MCP trust and permissions live.
    store
        .fail_model_change
        .store(false, std::sync::atomic::Ordering::SeqCst);
    session.apply_runtime_config(next_config).unwrap();
    assert!(session.config().trust_project);
    assert!(session.mcp_manager().unwrap().project_trusted());
    assert_eq!(session.permission_mode().as_str(), "accept-edits");
    assert_eq!(session.permission_rules().len(), 1);
}

#[cfg(feature = "mcp")]
#[test]
fn apply_runtime_config_rolls_back_all_state_without_model_change_on_rebuild_rejection() {
    use loom_runtime::session::{RebuildHook, RebuildView};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RejectingRebuildHook {
        reject: AtomicBool,
        before_commit_calls: AtomicUsize,
    }

    impl RebuildHook for RejectingRebuildHook {
        fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), loom_core::LoomError> {
            self.before_commit_calls.fetch_add(1, Ordering::SeqCst);
            if self.reject.load(Ordering::SeqCst) {
                return Err(loom_core::LoomError::new(
                    ErrorKind::Internal,
                    "injected rebuild rejection",
                ));
            }
            Ok(())
        }
    }

    let dir = tempdir().unwrap();
    let paths = test_paths(&dir);
    let mcp_dir = paths.workspace().join(".state");
    std::fs::create_dir_all(&mcp_dir).unwrap();
    std::fs::write(mcp_dir.join("mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

    let mut initial_config = openai_config("gpt-4.1");
    initial_config.trust_project = false;
    initial_config.permission_mode = Some("default".to_string());
    let resolved = resolve_for(&initial_config, "gpt-4.1");

    let store = Arc::new(MemorySessionStore::new());
    let rebuild_hook = Arc::new(RejectingRebuildHook {
        reject: AtomicBool::new(false),
        before_commit_calls: AtomicUsize::new(0),
    });
    let mcp_cfg = loom_runtime::mcp::McpConfig::paths(None, Some(mcp_dir.join("mcp.json")), false);
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .with_mcp_config(mcp_cfg)
        .without_extensions();
    let mut session = RuntimeSession::new(
        paths,
        initial_config,
        resolved,
        None,
        options,
        RuntimeHooks::new().with_rebuild_hook(rebuild_hook.clone()),
    )
    .unwrap();
    let session_id = session.session_id().to_string();
    let baseline_model_changes = loom_session::SessionStore::load(store.as_ref(), &session_id)
        .unwrap()
        .entries
        .iter()
        .filter(|e| matches!(e.kind, loom_session::EntryKind::ModelChange { .. }))
        .count();

    let mut next_config = openai_config("gpt-4.1-mini");
    next_config.trust_project = true;
    next_config.permission_mode = Some("accept-edits".to_string());
    next_config
        .permissions
        .rules
        .push(loom_runtime::PermissionRuleConfig {
            action: "allow".to_string(),
            tool: "bash".to_string(),
            ..Default::default()
        });

    rebuild_hook.reject.store(true, Ordering::SeqCst);
    rebuild_hook.before_commit_calls.store(0, Ordering::SeqCst);
    let err = session
        .apply_runtime_config(next_config.clone())
        .unwrap_err();
    assert!(err.message.contains("injected rebuild rejection"), "{err}");
    assert_eq!(rebuild_hook.before_commit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(session.model(), "gpt-4.1");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.active_provider_name(), UNCONFIGURED_PROVIDER_NAME);
    assert!(!session.config().trust_project);
    assert!(!session.mcp_manager().unwrap().project_trusted());
    assert_eq!(session.permission_mode().as_str(), "default");
    assert!(session.permission_rules().is_empty());

    let loaded = loom_session::SessionStore::load(store.as_ref(), &session_id).unwrap();
    let model_changes_after_reject = loaded
        .entries
        .iter()
        .filter(|e| matches!(e.kind, loom_session::EntryKind::ModelChange { .. }))
        .count();
    assert_eq!(
        model_changes_after_reject, baseline_model_changes,
        "rejected rebuild must not persist ModelChange"
    );

    // Once rebuild succeeds, apply commits in a single rebuild and appends ModelChange once.
    rebuild_hook.reject.store(false, Ordering::SeqCst);
    rebuild_hook.before_commit_calls.store(0, Ordering::SeqCst);
    session.apply_runtime_config(next_config).unwrap();
    assert_eq!(
        rebuild_hook.before_commit_calls.load(Ordering::SeqCst),
        1,
        "apply_runtime_config must rebuild exactly once even with trust flip"
    );
    assert_eq!(session.model(), "gpt-4.1-mini");
    assert!(session.config().trust_project);
    assert!(session.mcp_manager().unwrap().project_trusted());
    let loaded = loom_session::SessionStore::load(store.as_ref(), &session_id).unwrap();
    let model_changes_after_ok = loaded
        .entries
        .iter()
        .filter(|e| matches!(e.kind, loom_session::EntryKind::ModelChange { .. }))
        .count();
    assert_eq!(model_changes_after_ok, baseline_model_changes + 1);
}
