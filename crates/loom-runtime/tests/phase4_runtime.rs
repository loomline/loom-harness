//! Regression tests for feature-gated, lightweight, leak-free `loom-runtime`.

#[path = "extension_support/mod.rs"]
mod extension_support;
#[path = "session_support/mod.rs"]
mod session_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_app_server::SessionBackend;
use loom_core::{ErrorKind, LoomError, ModelEvent};
use loom_ext::extension_session::SessionControlRequest;
use loom_ext::{
    CacheSink, Generation, SessionMutation, SessionMutationDecision, SessionMutationHandler,
};
use loom_layout::WorkspaceLayout;
use loom_packages::{LockedPackage, Lockfile, package_tree_digest};
use loom_runtime::{
    ExtensionCacheSink, McpServerConfig, McpSettings, RuntimeHooks, RuntimeSession,
    RuntimeSessionBackend, SessionOptions, SimplePlanState,
    resolve_definition_model_with_providers,
};
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{RecordingFactory, RecordingHost, snapshot_with_extension};
use session_support::{TestEnv, bypass_config, custom_provider_config};

fn empty_provider() -> Arc<dyn loom_core::ModelProvider> {
    Arc::new(ScriptedProvider::new(vec![Vec::<ModelEvent>::new()]))
}

struct VetoSwitchHandler {
    calls: AtomicUsize,
}

#[async_trait]
impl SessionMutationHandler for VetoSwitchHandler {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        _ctx: &loom_ext::ExtensionContext,
    ) -> Result<SessionMutationDecision, LoomError> {
        if matches!(mutation, SessionMutation::Switch { .. }) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            return Ok(SessionMutationDecision::Veto("blocked reset".to_string()));
        }
        Ok(SessionMutationDecision::Continue)
    }
}

fn write_locked_subagent_package(
    user_packages_root: &Path,
    lockfile: &mut Lockfile,
    name: &str,
    subagent_name: &str,
    dependencies: Vec<String>,
) {
    let dir = user_packages_root.join(name).join("1.0.0");
    std::fs::create_dir_all(dir.join("agents")).unwrap();
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            r#"name = "{name}"
version = "1.0.0"
subagents = ["agents/{subagent_name}.toml"]
"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join("main.lua"), "-- package\n").unwrap();
    std::fs::write(
        dir.join("agents").join(format!("{subagent_name}.toml")),
        format!(
            r#"name = "{subagent_name}"
description = "Subagent from {name}"
prompt = "Help with {subagent_name}."
"#
        ),
    )
    .unwrap();
    let digest = package_tree_digest(&dir).unwrap();
    lockfile.upsert(LockedPackage {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        source: format!("local:{name}"),
        source_origin: None,
        resolved: Default::default(),
        digest: Some(digest),
        capabilities: Vec::new(),
        installed_path: Some(format!("{name}/1.0.0")),
        dependencies,
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
}

#[test]
fn extensions_disabled_skips_extension_runtime_and_bus_thread() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().without_extensions();
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    assert!(
        session.extension_runtime_opt().is_none(),
        "disabled extensions must not eagerly construct ExtensionRuntime"
    );
    assert!(session.extension_host().is_none());
    assert!(session.is_session_idle());
}

#[tokio::test]
async fn custom_permission_mode_is_accepted_on_session_and_backend() {
    let env = TestEnv::new();
    let mut config = bypass_config("gpt-4o-mini");
    config.permission_mode = Some("hands_free".to_string());
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_custom_permission_modes(vec!["hands_free".to_string()]);
    let hooks = RuntimeHooks::new().with_custom_permission_modes(vec!["review_only".to_string()]);
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        options,
        hooks,
    )
    .unwrap();
    assert_eq!(session.permission_mode().as_str(), "hands_free");

    let mut backend = RuntimeSessionBackend::new(session);
    backend.set_permission_mode("review_only").await.unwrap();
    assert_eq!(backend.session().permission_mode().as_str(), "review_only");
    let error = backend
        .set_permission_mode("nonexistent")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[test]
fn plan_state_none_omits_plan_capability_scope_key_and_session_info() {
    let env = TestEnv::new();
    let snapshot = snapshot_with_extension("fake-ext", 1, |_| {});
    let factory = Arc::new(RecordingFactory::new(snapshot));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_extension_host_factory(factory.clone());
    let session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(empty_provider()),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    let scope = session.main_scope();
    assert!(
        !scope.host.contains_key("plan_mode"),
        "scope.host must omit plan_mode when plan_state is None"
    );
    let requests = factory.captured();
    assert!(
        !requests[0].host_capabilities.supports("mode:plan"),
        "capabilities must omit mode:plan when plan_state is None"
    );
    let backend = RuntimeSessionBackend::new(session);
    assert!(
        backend.session_info().plan.is_none(),
        "SessionInfo.plan must be None when plan_state is None"
    );

    // Sanity check: configuring plan_state restores mode:plan and SessionInfo.plan,
    // while scope.host stays free of app-specific keys unless the host supplies a
    // ScopeMetadataProvider.
    let factory2 = Arc::new(RecordingFactory::new(snapshot_with_extension(
        "fake-ext",
        1,
        |_| {},
    )));
    let session_with_plan = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        env.options().with_extension_host_factory(factory2.clone()),
        RuntimeHooks::new()
            .with_plan_state(SimplePlanState::shared())
            .with_scope_metadata_provider(|| {
                let mut metadata = BTreeMap::new();
                metadata.insert("custom_flag".to_string(), json!(true));
                metadata
            }),
    )
    .unwrap();
    assert!(
        !session_with_plan
            .main_scope()
            .host
            .contains_key("plan_mode"),
        "loom-runtime must not hardcode plan_mode into scope.host"
    );
    assert_eq!(
        session_with_plan.main_scope().host.get("custom_flag"),
        Some(&json!(true))
    );
    assert!(
        factory2.captured()[0]
            .host_capabilities
            .supports("mode:plan")
    );
    assert!(
        RuntimeSessionBackend::new(session_with_plan)
            .session_info()
            .plan
            .is_some()
    );
}

#[test]
fn package_subagents_follow_topological_dependency_order_without_host_factory() {
    let env = TestEnv::new();
    let layout =
        WorkspaceLayout::new(&env.workspace, ".host-state").with_config_dir(&env.config_dir);
    let user_packages = layout.user_packages_dir().unwrap();
    let lock_path = layout.user_packages_lockfile().unwrap();
    std::fs::create_dir_all(&user_packages).unwrap();
    let mut lockfile = Lockfile::new();
    // "app" sorts before "base" alphabetically, but depends on "base".
    write_locked_subagent_package(
        &user_packages,
        &mut lockfile,
        "app",
        "app-agent",
        vec!["base".to_string()],
    );
    write_locked_subagent_package(
        &user_packages,
        &mut lockfile,
        "base",
        "base-agent",
        Vec::new(),
    );
    lockfile.save(&lock_path).unwrap();

    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();

    let names: Vec<&str> = session
        .package_subagents()
        .iter()
        .map(|definition| definition.name.as_str())
        .collect();
    assert_eq!(names, vec!["base-agent", "app-agent"]);
}

#[test]
fn protocol_command_infos_includes_mcp_when_attached() {
    let env = TestEnv::new();
    let mut settings = McpSettings::default();
    let mut server = McpServerConfig::command("true", std::iter::empty::<&str>());
    server.disabled = true;
    settings.servers.insert("demo".to_string(), server);
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        env.options().with_mcp_settings(settings),
        RuntimeHooks::new(),
    )
    .unwrap();

    assert!(
        session
            .protocol_command_infos()
            .iter()
            .any(|command| command.name == "mcp")
    );
}

#[test]
fn reset_to_new_session_invokes_vetoable_switch_mutation() {
    let env = TestEnv::new();
    let veto = Arc::new(VetoSwitchHandler {
        calls: AtomicUsize::new(0),
    });
    let veto_hook = veto.clone();
    let snapshot = snapshot_with_extension("fake-ext", 1, move |api| {
        api.on_session_mutation(veto_hook).unwrap();
    });
    let host = Arc::new(RecordingHost::new(snapshot));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        env.options(),
        RuntimeHooks::new().with_extension_host(
            host,
            loom_ext::ExecutionScope {
                session_id: "s".to_string(),
                agent_id: "s".to_string(),
                parent_session_id: None,
                agent_kind: loom_ext::AgentKind::Main,
                model: None,
                trigger: None,
                background_work: loom_ext::BackgroundWorkSummary::default(),
                host: BTreeMap::new(),
            },
        ),
    )
    .unwrap();

    let original_id = session.session_id().to_string();
    let error = session.reset_to_new_session().unwrap_err();
    assert!(error.message.contains("blocked reset"), "{error}");
    assert_eq!(veto.calls.load(Ordering::SeqCst), 1);
    assert_eq!(session.session_id(), original_id);
    assert_eq!(env.store.list().unwrap().len(), 1);
}

#[test]
fn extension_cache_sink_accepts_disambiguated_ids() {
    let dir = tempfile::tempdir().unwrap();
    let layout = WorkspaceLayout::new(dir.path().join("ws"), ".host-state");
    let cache = ExtensionCacheSink::new(&layout);
    let id = "ext@/tmp/a:1";
    cache.cache_set(id, "state", &json!({"ok": true})).unwrap();
    assert_eq!(
        cache.cache_get(id, "state").unwrap(),
        Some(json!({"ok": true}))
    );
    assert_eq!(cache.cache_list(id).unwrap(), vec!["state"]);
    assert!(cache.cache_delete(id, "state").unwrap());
}

#[tokio::test]
async fn run_command_drains_queued_session_controls() {
    let env = TestEnv::new();
    let snapshot = snapshot_with_extension("fake-ext", 1, |_| {});
    let factory = Arc::new(RecordingFactory::new(snapshot));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(empty_provider()),
        env.options().with_extension_host_factory(factory),
        RuntimeHooks::new(),
    )
    .unwrap();

    let runtime = session.extension_runtime();
    runtime.emit_session_control(SessionControlRequest::Shutdown {
        extension: "fake-ext".to_string(),
        generation: Generation::new(1),
    });
    assert!(!runtime.is_shutdown());
    let _ = session.run_command("missing-cmd", "").await;
    assert!(runtime.is_shutdown());
}

#[test]
fn resolve_definition_model_accepts_extra_extension_providers() {
    let config = custom_provider_config("ext_provider", "openai", &["ext-model"]);
    let catalog = loom_runtime::build_catalog(&config);
    let plain_config = loom_runtime::RuntimeConfig::default();
    assert!(
        resolve_definition_model_with_providers(
            &plain_config,
            &catalog,
            "openai",
            "ext_provider/ext-model",
            &[],
        )
        .is_err()
    );
    let resolved = resolve_definition_model_with_providers(
        &plain_config,
        &catalog,
        "openai",
        "ext_provider/ext-model",
        &["ext_provider"],
    )
    .unwrap();
    assert_eq!(resolved.provider, "ext_provider");
    assert_eq!(resolved.model, "ext-model");
}

#[test]
fn session_options_default_constructs_cleanly_for_no_default_features_check() {
    let options = SessionOptions::new();
    assert!(!options.extensions_disabled);
    assert!(options.custom_permission_modes.is_empty());
}
