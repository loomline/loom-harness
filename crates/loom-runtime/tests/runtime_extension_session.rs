mod extension_support;
mod session_support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEvent, AgentInput, ErrorKind, Message, ModelEvent, ModelProvider, PermissionMode,
    ToolGroup,
};
use loom_ext::{
    ExtensionRuntimeHost, Generation, InputDelivery, InputOutcome, InputRefusal, RegisteredSkill,
    RegisteredTemplate, RuntimeInputRequest,
};
use loom_protocol::results::CommandKind;
use loom_resources::ResourceSource;
use loom_runtime::{
    HostExtensionProvider, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions,
    SessionPaths,
};
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{
    DetachedProvider, NamedTool, RecordingDiscoveryHook, RecordingFactory, RecordingHost,
    RecordingSerializer, RecordingUserInput, RecordingValidator, empty_snapshot, error_contains,
    execution_scope, snapshot_with_extension, write_locked_user_package,
};
use session_support::{TestEnv, bypass_config};

fn request(trigger: &str, delivery: InputDelivery, key: &str, text: &str) -> RuntimeInputRequest {
    RuntimeInputRequest::new(trigger, delivery, key, AgentInput::text(text))
}

fn model_name(config: &RuntimeConfig) -> String {
    config
        .model
        .clone()
        .unwrap_or_else(|| "gpt-4o-mini".to_string())
}

fn start_with(
    env: &TestEnv,
    config: RuntimeConfig,
    provider: Arc<dyn ModelProvider>,
    hooks: RuntimeHooks,
    options: SessionOptions,
) -> RuntimeSession {
    let model = model_name(&config);
    let resolved = env.resolved(&config, &model);
    RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap()
}

fn try_start(
    env: &TestEnv,
    config: RuntimeConfig,
    provider: Arc<dyn ModelProvider>,
    hooks: RuntimeHooks,
    options: SessionOptions,
) -> Result<RuntimeSession, loom_core::LoomError> {
    let model = model_name(&config);
    let resolved = env.resolved(&config, &model);
    RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
}

fn empty_provider() -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::new(Vec::new()))
}

fn tool_names(session: &RuntimeSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

fn optioned(env: &TestEnv) -> SessionOptions {
    env.options().with_config_dir(env.config_dir.clone())
}

#[test]
fn disabled_session_skips_factory_and_preloaded_host_surface() {
    let env = TestEnv::new();
    let snapshot = snapshot_with_extension("fake-ext", 1, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "desc", "body"))
            .unwrap();
        api.register_tool(Arc::new(NamedTool::new("ext-marker-tool")))
            .unwrap();
    });

    for config in [
        RuntimeConfig {
            extensions_enabled: Some(false),
            ..bypass_config("gpt-4o-mini")
        },
        RuntimeConfig {
            extensions: BTreeMap::from([("enabled".to_string(), json!(false))]),
            ..bypass_config("gpt-4o-mini")
        },
    ] {
        let factory = Arc::new(RecordingFactory::new(snapshot.clone()));
        let session = start_with(
            &env,
            config,
            empty_provider(),
            RuntimeHooks::new(),
            optioned(&env).with_extension_host_factory(factory.clone()),
        );
        assert_eq!(factory.create_calls(), 0);
        assert!(session.extension_host().is_none());
        assert!(session.extension_provider().is_none());
        assert!(session.resources().skill("ext-skill").is_none());
        assert!(!tool_names(&session).contains(&"ext-marker-tool".to_string()));
    }

    let disabled_by_options = [
        optioned(&env).without_extensions(),
        optioned(&env).with_extension_host(None),
    ];
    for options in disabled_by_options {
        let host = Arc::new(RecordingHost::new(snapshot.clone()));
        let hooks = RuntimeHooks::new()
            .with_extension_host(host.clone(), execution_scope("placeholder", "placeholder"));
        let session = start_with(
            &env,
            bypass_config("gpt-4o-mini"),
            empty_provider(),
            hooks,
            options,
        );
        assert!(session.extension_host().is_none());
        assert!(session.extension_provider().is_none());
        assert!(session.resources().skill("ext-skill").is_none());
        assert!(!tool_names(&session).contains(&"ext-marker-tool".to_string()));
        assert!(session.hooks().is_empty());
        assert!(
            host.log().is_empty(),
            "disabled preloaded host got calls: {:?}",
            host.log()
        );
    }

    let preloaded = Arc::new(RecordingHost::new(snapshot));
    let hooks = RuntimeHooks::new().with_extension_host(
        preloaded.clone(),
        execution_scope("placeholder", "placeholder"),
    );
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env),
    );
    assert!(session.extension_host().is_some());
    assert!(tool_names(&session).contains(&"ext-marker-tool".to_string()));
    assert!(!preloaded.log().is_empty());
}

#[test]
fn runtime_extension_configs_preserve_raw_tables_and_disable_nested_extension() {
    let env = TestEnv::new();
    let raw_fake = json!({
        "enabled": false,
        "mode": "fast",
        "nested": {"enabled": true}
    });
    let raw_other = json!({"enabled": true, "count": 2});
    let config = RuntimeConfig {
        extensions: BTreeMap::from([
            ("enabled".to_string(), json!(true)),
            ("fake-ext".to_string(), raw_fake.clone()),
            ("other".to_string(), raw_other.clone()),
        ]),
        ..bypass_config("gpt-4o-mini")
    };
    assert!(config.extensions_host_enabled());
    assert!(!config.extension_enabled("fake-ext", "fake-ext"));
    assert!(config.extension_enabled("other", "other"));

    let factory = Arc::new(RecordingFactory::new(snapshot_with_extension(
        "fake-ext",
        1,
        |_| {},
    )));
    let session = start_with(
        &env,
        config,
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_factory(factory.clone()),
    );
    let captured = factory.captured();
    assert_eq!(captured.len(), 1);
    let configs = &captured[0].extension_configs;
    assert_eq!(configs.len(), 2);
    assert!(!configs.contains_key("enabled"));
    assert_eq!(configs.get("fake-ext"), Some(&raw_fake));
    assert_eq!(configs.get("other"), Some(&raw_other));

    let result = session.extension_runtime().admit_request(
        "fake-ext",
        Generation::new(1),
        request("user", InputDelivery::StartIfIdle, "k1", "hello"),
    );
    assert_eq!(result.outcome, InputOutcome::Refused);
    assert_eq!(result.reason, Some(InputRefusal::Disabled));
}

#[tokio::test]
async fn preloaded_host_merges_resources_runs_discovery_and_aligns_scope_identity() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let snapshot = snapshot_with_extension("fake-ext", 1, |api| {
        api.register_skill(RegisteredSkill::new(
            "ext-skill",
            "Extension skill",
            "Extension body.",
        ))
        .unwrap();
        api.register_template(RegisteredTemplate::new(
            "ext-tpl",
            "Extension template",
            "Template $1",
        ))
        .unwrap();
    });
    let discovery = Arc::new(RecordingDiscoveryHook::with_delay(5));
    let host = Arc::new(RecordingHost::new(snapshot).with_discovery_hook(discovery.clone()));
    let hooks = RuntimeHooks::new()
        .with_extension_host(host.clone(), execution_scope("placeholder", "placeholder"));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        provider.clone(),
        hooks,
        optioned(&env),
    );

    assert!(session.extension_host().is_some());
    assert!(session.extension_provider().is_some());
    assert!(tool_names(&session).contains(&"ext-marker-tool".to_string()));
    assert_eq!(session.hooks().len(), 1);
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Extension body."
    );
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().source,
        ResourceSource::Extension
    );
    assert_eq!(
        session.resources().template("ext-tpl").unwrap().body,
        "Template $1"
    );
    assert_eq!(
        session.resources().skill("hook-skill").unwrap().body,
        "Hook body."
    );
    assert_eq!(
        session.resources().template("hook-template").unwrap().body,
        "Hook $1"
    );
    assert_eq!(discovery.calls.load(Ordering::SeqCst), 1);
    {
        let contexts = discovery.contexts.lock().unwrap();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].workspace, env.workspace);
        assert_eq!(contexts[0].config_dir, env.config_dir);
        assert!(!contexts[0].project_trusted);
    }

    let session_id = session.session_id().to_string();
    let main_scope = session.main_scope();
    assert_eq!(main_scope.session_id, session_id);
    assert_eq!(main_scope.agent_id, session_id);
    assert_eq!(main_scope.host.get("provider"), Some(&json!("openai")));
    assert_eq!(
        main_scope.host.get("permission_mode"),
        Some(&json!("bypass"))
    );
    let scopes = host.scopes();
    assert!(!scopes.is_empty());
    for scope in &scopes {
        assert_eq!(scope.session_id, session_id);
        assert_eq!(scope.agent_id, session_id);
    }
    assert_eq!(host.count_logged("scoped:placeholder:placeholder"), 0);
    assert!(
        host.log()
            .iter()
            .any(|entry| entry == &format!("scoped:{session_id}:{session_id}")),
        "{:?}",
        host.log()
    );

    let mut events = Vec::new();
    let reason = session
        .run_turn("hello", loom_core::CancellationToken::new(), &mut |event| {
            events.push(event.clone());
        })
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.clone().unwrap_or_default();
    assert!(system.contains("marker-hook"), "{system}");
    assert!(system.contains("marker-middleware"), "{system}");
    assert!(
        requests[0]
            .tools
            .iter()
            .any(|definition| definition.name == "ext-marker-tool")
    );

    session
        .set_permission_mode(PermissionMode::new(PermissionMode::DEFAULT))
        .unwrap();
    let scopes = host.scopes();
    let last = scopes.last().unwrap();
    assert_eq!(last.session_id, session_id);
    assert_eq!(last.agent_id, session_id);
    assert_eq!(last.host.get("permission_mode"), Some(&json!("default")));
}

#[tokio::test]
async fn discovery_runs_without_config_dir_and_reload_uses_changed_resources() {
    let env = TestEnv::new();
    let snapshot1 = snapshot_with_extension("fake-ext", 1, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v1", "Version one."))
            .unwrap();
    });
    let discovery = Arc::new(RecordingDiscoveryHook::new());
    let host = Arc::new(RecordingHost::new(snapshot1).with_discovery_hook(discovery.clone()));
    let hooks = RuntimeHooks::new().with_extension_host(host.clone(), execution_scope("s", "s"));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        SessionPaths::new(&env.workspace, ".host-state"),
        config,
        resolved,
        Some(empty_provider()),
        env.options(),
        hooks,
    )
    .unwrap();
    assert!(session.extension_host().is_some());
    assert_eq!(discovery.calls.load(Ordering::SeqCst), 1);
    assert!(
        discovery.contexts.lock().unwrap()[0]
            .config_dir
            .as_os_str()
            .is_empty(),
        "missing config_dir must not promote workspace to user config dir"
    );
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version one."
    );
    assert!(session.resources().skill("hook-skill").is_some());

    let snapshot2 = snapshot_with_extension("fake-ext", 2, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v2", "Version two."))
            .unwrap();
    });
    host.set_next_snapshot(snapshot2);
    host.mark_changed();
    assert!(session.reload_extensions());
    assert_eq!(discovery.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version two."
    );
    assert!(host.log().iter().any(|entry| entry == "reload_if_changed"));
    assert_eq!(session.extension_infos().0, 2);
}

#[tokio::test]
async fn preloaded_host_reload_discovers_packages_dirs_and_validates_entries() {
    let env = TestEnv::new();
    write_locked_user_package(&env.config_dir, &env.workspace, ".host-state", "alpha");
    let validator = Arc::new(RecordingValidator::new());
    let snapshot1 = snapshot_with_extension("fake-ext", 1, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v1", "Version one."))
            .unwrap();
    });
    let host = Arc::new(RecordingHost::new(snapshot1));
    let hooks = RuntimeHooks::new().with_extension_host(host.clone(), execution_scope("s", "s"));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env).with_package_validator(validator.clone()),
    );
    assert!(session.resources().skill("alpha-skill").is_some());
    assert_eq!(validator.calls.lock().unwrap().as_slice(), ["alpha"]);

    write_locked_user_package(&env.config_dir, &env.workspace, ".host-state", "beta");
    let snapshot2 = snapshot_with_extension("fake-ext", 2, |api| {
        api.register_skill(RegisteredSkill::new("ext-skill", "v2", "Version two."))
            .unwrap();
    });
    host.set_next_snapshot(snapshot2);
    host.mark_changed();
    assert!(session.reload_extensions());
    assert!(session.resources().skill("alpha-skill").is_some());
    assert!(session.resources().skill("beta-skill").is_some());
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().body,
        "Version two."
    );
    let calls = validator.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|name| name == "alpha"));
    assert!(calls.iter().any(|name| name == "beta"));
    let recorded_dirs = host.reload_package_dirs();
    assert_eq!(recorded_dirs.len(), 1);
    assert_eq!(recorded_dirs[0].len(), 2);
    assert!(
        recorded_dirs[0]
            .iter()
            .any(|dir| dir.ends_with("alpha/1.0.0"))
    );
    assert!(
        recorded_dirs[0]
            .iter()
            .any(|dir| dir.ends_with("beta/1.0.0"))
    );
    assert!(
        host.log()
            .iter()
            .any(|entry| entry == "reload_with_package_dirs:2")
    );
    let capabilities = host.reload_capabilities();
    assert!(capabilities.last().unwrap().is_some());
    assert_eq!(session.extension_infos().0, 2);
}

#[tokio::test]
async fn preloaded_host_switch_session_runs_lifecycle_and_rolls_back_on_error() {
    let env = TestEnv::new();
    let snapshot = snapshot_with_extension("fake-ext", 1, |_| {});
    let host = Arc::new(RecordingHost::new(snapshot));
    let hooks = RuntimeHooks::new()
        .with_extension_host(host.clone(), execution_scope("placeholder", "placeholder"));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env),
    );
    let current = session.session_id().to_string();
    let target = env.store.create().unwrap().id;
    assert_ne!(current, target);

    host.set_start_error(Some("switch denied"));
    let error = session.switch_session(&target).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error_contains(&error, "switch denied"));
    assert_eq!(session.session_id(), current);
    assert!(host.count_logged("clear_ephemeral") >= 1);
    assert!(
        host.log()
            .iter()
            .any(|entry| entry == "session_start:Switch")
    );

    host.set_start_error(None);
    session.switch_session(&target).await.unwrap();
    assert_eq!(session.session_id(), target);
    assert!(host.count_logged("clear_ephemeral") >= 2);
    assert!(host.count_logged("session_start:Switch") >= 2);
    assert_eq!(session.extension_runtime().last_trigger(), "resume");
    let last_scope = host.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, target);
    assert_eq!(last_scope.agent_id, target);
    assert!(
        host.log()
            .iter()
            .any(|entry| { entry == &format!("set_session_scope:{target}:{target}:{target}") })
    );

    let error = session.switch_session("  ").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    let error = session.switch_session("missing-session").await.unwrap_err();
    assert!(error_contains(&error, "session not found"));
    assert_eq!(session.session_id(), target);
}

#[test]
fn conflicting_extension_host_sources_fail_closed() {
    let env = TestEnv::new();
    let factory = Arc::new(RecordingFactory::empty());
    let host_a = Arc::new(RecordingHost::new(empty_snapshot(1)));
    let hooks = RuntimeHooks::new().with_extension_host(host_a.clone(), execution_scope("s", "s"));
    let error = try_start(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env).with_extension_host_factory(factory.clone()),
    )
    .err()
    .expect("factory plus preloaded host must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error_contains(&error, "extension host conflict"));
    assert_eq!(factory.create_calls(), 0);
    assert!(host_a.log().is_empty());

    let host_b = Arc::new(RecordingHost::new(empty_snapshot(1)));
    let hooks = RuntimeHooks::new()
        .with_extension_host(host_a.clone(), execution_scope("s", "s"))
        .with_extension_provider(Arc::new(HostExtensionProvider::new(
            host_b,
            execution_scope("s", "s"),
        )));
    let error = try_start(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env),
    )
    .err()
    .expect("mismatched host and provider must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error_contains(&error, "different extension hosts"));
    assert!(host_a.log().is_empty());

    let hooks = RuntimeHooks::new()
        .with_extension_host(host_a.clone(), execution_scope("s", "s"))
        .with_extension_provider(Arc::new(DetachedProvider));
    let error = try_start(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env),
    )
    .err()
    .expect("host plus unrelated provider must fail");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error_contains(&error, "unrelated extension provider"));
    assert!(host_a.log().is_empty());

    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new()
            .with_extension_host(host_a.clone(), execution_scope("s", "s"))
            .with_extension_provider(Arc::new(HostExtensionProvider::new(
                host_a.clone(),
                execution_scope("s", "s"),
            ))),
        optioned(&env),
    );
    assert!(session.extension_host().is_some());
    assert!(tool_names(&session).contains(&"ext-marker-tool".to_string()));
}

#[test]
fn host_capabilities_advertise_option_and_hook_features() {
    let env = TestEnv::new();
    let factory = Arc::new(RecordingFactory::empty());
    let hooks = RuntimeHooks::new()
        .with_extension_features(["extra"])
        .with_extension_feature("voice");
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env)
            .with_extension_host_factory(factory.clone())
            .with_extension_features(["scripting"]),
    );
    assert_eq!(session.services().extension_features(), ["scripting"]);
    let captured = factory.captured();
    let capabilities = &captured[0].host_capabilities;
    assert!(capabilities.supports("feature:scripting"));
    assert!(capabilities.supports("feature:voice"));
    assert!(capabilities.supports("feature:extra"));
    assert!(!capabilities.supports("feature:absent"));
    let host_caps = factory.hosts()[0].host_capabilities();
    assert!(host_caps.supports("feature:scripting"));
    assert!(host_caps.supports("feature:voice"));
    assert!(host_caps.supports("feature:extra"));
}

#[tokio::test]
async fn backend_slots_persist_user_broker_child_sink_and_serializer() {
    let env = TestEnv::new();
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env),
    );
    assert!(session.user_input_broker().is_none());
    let broker = Arc::new(RecordingUserInput::new("answer"));
    session.set_user_input_broker(Some(broker.clone()));
    let installed = session.user_input_broker().unwrap();
    assert_eq!(
        loom_core::UserInputBroker::request_user_input(installed.as_ref(), "question")
            .await
            .unwrap(),
        "answer"
    );
    assert_eq!(broker.prompts.lock().unwrap().as_slice(), ["question"]);
    session.set_user_input_broker(None);
    assert!(session.user_input_broker().is_none());

    session.set_child_event_sink(Arc::new(|session_id: String, event: AgentEvent| {
        let _ = (session_id, event);
    }));
    assert!(session.child_event_sink().is_some());
    let forwarded = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let forwarded_sink = forwarded.clone();
    session.set_child_event_sink(Arc::new(move |session_id, event| {
        forwarded_sink
            .lock()
            .unwrap()
            .push((session_id, format!("{event:?}").chars().take(8).collect()));
    }));
    session.emit_child_event("child-1", &AgentEvent::AgentStart);
    let entries = forwarded.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "child-1");
    drop(entries);

    assert_eq!(session.serialize_child_event(|| 41 + 1), 42);
    let serializer = Arc::new(RecordingSerializer::default());
    session.set_child_event_serializer(serializer.clone());
    assert!(session.child_event_serializer().is_some());
    assert_eq!(session.serialize_child_event(|| 7), 7);
    assert_eq!(serializer.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn session_toolkit_injects_tool_search_for_tool_groups() {
    let env = TestEnv::new();
    let hooks = RuntimeHooks::new()
        .with_base_tools([
            Arc::new(NamedTool::new("fetch")) as Arc<dyn loom_core::Tool>,
            Arc::new(NamedTool::new("read_file")) as Arc<dyn loom_core::Tool>,
        ])
        .with_tool_groups([ToolGroup::new("web", "browse the web", ["fetch"], false)]);
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env),
    );
    assert!(session.toolkit().is_tool_active("tool_search"));
    assert!(!session.toolkit().is_tool_active("fetch"));
    assert!(session.toolkit().is_tool_active("read_file"));
    let definitions = session.active_tool_definitions();
    let search = definitions
        .iter()
        .find(|definition| definition.name == "tool_search")
        .expect("tool_search injected for groups");
    assert!(search.description.contains("web: browse the web"));
    assert!(
        session
            .toolkit()
            .all_tools()
            .iter()
            .any(|tool| tool.name() == "tool_search")
    );
    assert!(
        session
            .tools()
            .iter()
            .all(|tool| tool.name() != "tool_search")
    );
    let commands = session.protocol_command_infos();
    assert!(
        commands
            .iter()
            .all(|command| command.kind != CommandKind::Extension)
    );
}
