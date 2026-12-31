mod extension_support;
mod session_support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use loom_core::{
    AgentEvent, ErrorKind, Message, ModelEvent, ModelProvider, PermissionMode, ToolGroup,
};
use loom_ext::abi::SERVICE_INPUT_ADMISSION;
use loom_ext_host::CompositeExtensionHost;
use loom_protocol::results::CommandKind;
use loom_resources::ResourceSource;
use loom_runtime::{RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths};
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{
    MarkerHook, MarkerMiddleware, NamedTool, RecordingAbiDiscoveryHook, RecordingAdapter,
    RecordingSerializer, RecordingSource, RecordingUserInput, RecordingValidator, TestExt,
    error_contains, spec_with, write_locked_user_package,
};
use session_support::{TestEnv, bypass_config};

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
fn disabled_session_skips_source_and_preloaded_host_surface() {
    let env = TestEnv::new();
    let ext = Arc::new(
        TestExt::new("fake-ext")
            .with_skill("ext-skill", "desc", "body")
            .with_tool(Arc::new(NamedTool::new("ext-marker-tool"))),
    );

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
        let adapter = Arc::new(RecordingAdapter::new(vec![ext.clone()]));
        let source = Arc::new(RecordingSource::new(adapter.specs()));
        let session = start_with(
            &env,
            config,
            empty_provider(),
            RuntimeHooks::new(),
            optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        );
        assert_eq!(source.calls(), 0);
        assert_eq!(adapter.load_calls(), 0);
        assert!(session.composite_host().is_none());
        assert!(session.extension_controller().is_none());
        assert!(session.resources().skill("ext-skill").is_none());
        assert!(!tool_names(&session).contains(&"ext-marker-tool".to_string()));
    }

    let disabled_by_options = [
        optioned(&env).without_extensions(),
        optioned(&env).with_extension_host(None),
    ];
    for options in disabled_by_options {
        let session = start_with(
            &env,
            bypass_config("gpt-4o-mini"),
            empty_provider(),
            RuntimeHooks::new(),
            options,
        );
        assert!(session.composite_host().is_none());
        assert!(session.extension_controller().is_none());
        assert!(session.resources().skill("ext-skill").is_none());
        assert!(!tool_names(&session).contains(&"ext-marker-tool".to_string()));
        assert!(session.hooks().is_empty());
    }

    let preloaded = Arc::new(CompositeExtensionHost::builder().build());
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_composite_host(preloaded.clone()),
    );
    assert!(session.composite_host().is_some());
    assert!(Arc::ptr_eq(session.composite_host().unwrap(), &preloaded));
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

    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let session = start_with(
        &env,
        config,
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_with(adapter, source.clone())),
    );
    let contexts = source.contexts();
    assert_eq!(contexts.len(), 1);
    let configs = &contexts[0].extension_configs;
    assert_eq!(configs.len(), 2);
    assert!(!configs.contains_key("enabled"));
    assert_eq!(configs.get("fake-ext"), Some(&raw_fake));
    assert_eq!(configs.get("other"), Some(&raw_other));
    assert!(session.extension_controller().is_some());
    let _ = SERVICE_INPUT_ADMISSION;
}

#[tokio::test]
async fn extension_host_merges_resources_runs_discovery_and_aligns_scope_identity() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    let discovery = Arc::new(RecordingAbiDiscoveryHook::with_delay(5));
    let ext = Arc::new(
        TestExt::new("fake-ext")
            .with_tool(Arc::new(NamedTool::new("ext-marker-tool")))
            .with_hook(Arc::new(MarkerHook))
            .with_middleware_for_points(
                "ext-marker-mw",
                [loom_core::MiddlewarePoint::SystemPrompt],
                Arc::new(MarkerMiddleware),
            )
            .with_skill("ext-skill", "Extension skill", "Extension body.")
            .with_template("ext-tpl", "Extension template", "Template $1")
            .with_discovery_hook(discovery.clone()),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        provider.clone(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source)),
    );

    assert!(session.composite_host().is_some());
    assert!(session.extension_controller().is_some());
    assert!(tool_names(&session).contains(&"ext-marker-tool".to_string()));
    assert_eq!(session.hooks().len(), 1);
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Extension body."
    );
    assert_eq!(
        session.resources().skill("ext-skill").unwrap().source(),
        ResourceSource::Extension
    );
    assert_eq!(
        session.resources().template("ext-tpl").unwrap().body,
        "Template $1"
    );
    assert_eq!(
        session
            .resources()
            .skill("hook-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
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
    assert_eq!(main_scope.agent_id, None);
    assert_eq!(
        main_scope.host_metadata.get("provider"),
        Some(&json!("openai"))
    );
    assert_eq!(
        main_scope.host_metadata.get("permission_mode"),
        Some(&json!("bypass"))
    );
    let scopes = adapter.scopes();
    assert!(!scopes.is_empty());
    for scope in &scopes {
        assert_eq!(scope.session_id, session_id);
        assert_eq!(scope.agent_id, None);
    }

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
    let scopes = adapter.scopes();
    let last = scopes.last().unwrap();
    assert_eq!(last.session_id, session_id);
    assert_eq!(last.agent_id, None);
    assert_eq!(
        last.host_metadata.get("permission_mode"),
        Some(&json!("default"))
    );
}

#[tokio::test]
async fn discovery_runs_without_config_dir_and_reload_uses_changed_resources() {
    let env = TestEnv::new();
    let discovery = Arc::new(RecordingAbiDiscoveryHook::new());
    let ext1 = Arc::new(
        TestExt::new("fake-ext")
            .with_skill("ext-skill", "v1", "Version one.")
            .with_discovery_hook(discovery.clone()),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext1]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        SessionPaths::new(&env.workspace, ".host-state"),
        config,
        resolved,
        Some(empty_provider()),
        env.options()
            .with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(session.composite_host().is_some());
    assert_eq!(discovery.calls.load(Ordering::SeqCst), 1);
    assert!(
        discovery.contexts.lock().unwrap()[0]
            .config_dir
            .as_os_str()
            .is_empty(),
        "missing config_dir must not promote workspace to user config dir"
    );
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version one."
    );
    assert!(session.resources().skill("hook-skill").is_some());

    let ext2 = Arc::new(
        TestExt::new("fake-ext")
            .with_skill("ext-skill", "v2", "Version two.")
            .with_discovery_hook(discovery.clone()),
    );
    adapter.set_extensions(vec![ext2]);
    source.set_specs(adapter.specs());
    assert!(session.reload_extensions());
    assert_eq!(discovery.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version two."
    );
    assert_eq!(session.extension_infos().0, 2);
}

#[tokio::test]
async fn reload_discovers_packages_dirs_and_validates_entries() {
    let env = TestEnv::new();
    write_locked_user_package(&env.config_dir, &env.workspace, ".host-state", "alpha");
    let validator = Arc::new(RecordingValidator::new());
    let ext1 = Arc::new(TestExt::new("fake-ext").with_skill("ext-skill", "v1", "Version one."));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext1]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env)
            .with_package_validator(validator.clone())
            .with_extension_host_spec(spec_with(adapter.clone(), source.clone())),
    );
    assert!(session.resources().skill("alpha-skill").is_some());
    assert_eq!(validator.calls.lock().unwrap().as_slice(), ["alpha"]);

    write_locked_user_package(&env.config_dir, &env.workspace, ".host-state", "beta");
    let ext2 = Arc::new(TestExt::new("fake-ext").with_skill("ext-skill", "v2", "Version two."));
    adapter.set_extensions(vec![ext2]);
    source.set_specs(adapter.specs());
    assert!(session.reload_extensions());
    assert!(session.resources().skill("alpha-skill").is_some());
    assert!(session.resources().skill("beta-skill").is_some());
    assert_eq!(
        session
            .resources()
            .skill("ext-skill")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Version two."
    );
    let calls = validator.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|name| name == "alpha"));
    assert!(calls.iter().any(|name| name == "beta"));
    let reload_ctx = source.contexts().last().cloned().unwrap();
    assert_eq!(reload_ctx.package_dirs.len(), 2);
    assert!(
        reload_ctx
            .package_dirs
            .iter()
            .any(|dir| dir.ends_with("alpha/1.0.0"))
    );
    assert!(
        reload_ctx
            .package_dirs
            .iter()
            .any(|dir| dir.ends_with("beta/1.0.0"))
    );
    assert_eq!(session.extension_infos().0, 2);
}

#[tokio::test]
async fn switch_session_runs_lifecycle_and_rolls_back_on_error() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_with(adapter.clone(), source)),
    );
    let current = session.session_id().to_string();
    let target = env.store.create().unwrap().id;
    assert_ne!(current, target);

    adapter.set_start_error(Some("switch denied"));
    session.switch_session(&target).await.unwrap();
    assert_eq!(session.session_id(), target);
    assert_eq!(session.last_trigger(), "resume");
    let last_scope = adapter.scopes().last().cloned().unwrap();
    assert_eq!(last_scope.session_id, target);
    assert_eq!(last_scope.agent_id, None);
    assert!(adapter.count_logged("session_start:Switch") >= 1);

    let error = session.switch_session("  ").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    let error = session.switch_session("missing-session").await.unwrap_err();
    assert!(error_contains(&error, "session not found"));
    assert_eq!(session.session_id(), target);
}

#[test]
fn host_capabilities_advertise_option_features() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let hooks = RuntimeHooks::new();
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        hooks,
        optioned(&env)
            .with_extension_host_spec(spec_with(adapter.clone(), source.clone()))
            .with_extension_features(["scripting", "extra"])
            .with_extension_feature("voice"),
    );
    assert_eq!(
        session.services().extension_features(),
        ["scripting", "extra", "voice"]
    );
    let contexts = source.contexts();
    let capabilities = &contexts[0].host_capabilities;
    assert!(capabilities.supports("feature:scripting"));
    assert!(capabilities.supports("feature:voice"));
    assert!(capabilities.supports("feature:extra"));
    assert!(!capabilities.supports("feature:absent"));
    let seen = adapter.capabilities_seen();
    assert!(seen[0].contains("feature:scripting"));
    assert!(seen[0].contains("feature:voice"));
    assert!(seen[0].contains("feature:extra"));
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
    assert!(search.description.contains("BM25 ranked"));
    assert!(!search.description.contains("Available groups:"));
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

#[tokio::test]
async fn hook_contribution_metadata_stage_once_and_point_preserved_through_runtime_session() {
    use async_trait::async_trait;
    use loom_core::LoomError;

    struct StageHook {
        label: &'static str,
        order: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl loom_core::Hook for StageHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<loom_core::TurnEndAction, LoomError> {
            self.order.lock().unwrap().push(self.label);
            Ok(loom_core::TurnEndAction::default())
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _event: &loom_core::HookEvent,
        ) -> Result<(), LoomError> {
            self.order.lock().unwrap().push("unexpected-event");
            Ok(())
        }
    }

    let order = Arc::new(Mutex::new(Vec::new()));
    let late = loom_ext::abi::HookContribution::new(
        Arc::new(StageHook {
            label: "late",
            order: order.clone(),
        }),
        loom_core::HookRegistration::new("late")
            .with_stage(loom_core::HookRegistration::STAGE_LATE)
            .with_point(loom_core::HookPoint::TurnEnd),
        [loom_core::HookPoint::TurnEnd],
    );
    let early_once = loom_ext::abi::HookContribution::new(
        Arc::new(StageHook {
            label: "early-once",
            order: order.clone(),
        }),
        loom_core::HookRegistration::new("early-once")
            .with_stage(loom_core::HookRegistration::STAGE_EARLY)
            .with_once(true)
            .with_point(loom_core::HookPoint::TurnEnd),
        [loom_core::HookPoint::TurnEnd],
    );

    let ext = Arc::new(
        TestExt::new("meta-ext")
            .with_hook_contribution(late)
            .with_hook_contribution(early_once),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let env = TestEnv::new();
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_with(adapter, source)),
    );

    let hook_ctx = loom_core::ReadonlyContext::default();
    // Non-matching point does not invoke hook or burn `once`.
    session
        .hooks()
        .emit(&hook_ctx, &loom_core::HookEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    assert!(order.lock().unwrap().is_empty());

    // First TurnEnd dispatches in `(stage, seq)` order: early-once before late.
    session
        .hooks()
        .on_turn_end(&hook_ctx, 1, false)
        .await
        .unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["early-once", "late"]);

    // Second TurnEnd skips consumed `early-once` and runs `late` again.
    order.lock().unwrap().clear();
    session
        .hooks()
        .on_turn_end(&hook_ctx, 2, false)
        .await
        .unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["late"]);
}

#[tokio::test]
async fn backend_call_extension_rpc_enforces_capability_and_mints_lease() {
    use async_trait::async_trait;
    use loom_app_server::ExtensionFacet;
    use loom_core::LoomError;

    struct EchoLeaseService;

    #[async_trait]
    impl loom_ext::abi::ServiceHandler for EchoLeaseService {
        fn service_name(&self) -> &str {
            "rpc-check"
        }

        fn required_capability(&self, _method: &str) -> Option<&str> {
            None
        }

        async fn invoke(
            &self,
            call: loom_ext::abi::ServiceCall,
        ) -> Result<serde_json::Value, loom_ext::abi::ServiceError> {
            Ok(json!({
                "has_lease": call.lease.is_some(),
                "generation": call.generation,
                "session_id": call.scope.session_id,
                "params": call.params,
            }))
        }
    }

    struct RpcExt {
        manifest: loom_ext::abi::AbiManifest,
    }

    #[async_trait]
    impl loom_ext_host::NativeExtension for RpcExt {
        fn id(&self) -> &str {
            "rpc-ext"
        }

        fn origin(&self) -> loom_ext::abi::ExtensionOrigin {
            loom_ext::abi::ExtensionOrigin::extension("rpc-ext")
        }

        fn manifest(&self) -> loom_ext::abi::AbiManifest {
            self.manifest.clone()
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn loom_ext::abi::HostServiceRouter>,
        ) -> Result<loom_ext::abi::ExtensionContribution, LoomError> {
            let mut contrib = loom_ext::abi::ExtensionContribution::new(
                "rpc-ext",
                loom_ext::abi::ExtensionOrigin::extension("rpc-ext"),
            );
            let handler = Arc::new(EchoLeaseService);
            contrib
                .rpc_methods
                .push(loom_ext::abi::RpcMethodContribution::new(
                    "rpc-ext",
                    "ping",
                    Some(loom_ext::abi::HOOK_REGISTER.to_string()),
                    handler.clone(),
                ));
            contrib
                .rpc_methods
                .push(loom_ext::abi::RpcMethodContribution::new(
                    "rpc-ext",
                    "forbidden",
                    Some("admin:missing".to_string()),
                    handler,
                ));
            Ok(contrib)
        }
    }

    let ext = Arc::new(RpcExt {
        manifest: extension_support::ext_manifest(
            "rpc-ext",
            vec![loom_ext::abi::HOOK_REGISTER.to_string()],
        ),
    });
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let env = TestEnv::new();
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_with(adapter, source)),
    );
    let expected_session_id = session.session_id().to_string();
    let mut backend = loom_runtime::RuntimeSessionBackend::new(session);

    let ok = backend
        .call_extension_rpc("ext/rpc-ext/ping", json!({ "v": 1 }))
        .await
        .unwrap();
    assert_eq!(ok["has_lease"], json!(true));
    assert_eq!(ok["generation"], json!(1));
    assert_eq!(ok["session_id"], json!(expected_session_id));
    assert_eq!(ok["params"], json!({ "v": 1 }));

    let err = backend
        .call_extension_rpc("ext/rpc-ext/forbidden", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Permission);
    assert!(err.message.contains("admin:missing"), "{}", err.message);
}

#[tokio::test]
async fn extra_middlewares_run_after_extension_middlewares_preserving_onion_order() {
    use async_trait::async_trait;
    use loom_core::{
        CancellationToken, LoomError, Middleware, MiddlewareContext, Next, SystemPrompt,
    };
    use loom_runtime::{MiddlewareLayer, MiddlewareSlot};

    struct OrderMiddleware {
        label: &'static str,
        trace: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Middleware for OrderMiddleware {
        fn name(&self) -> &str {
            self.label
        }

        async fn system_prompt(
            &self,
            _ctx: &MiddlewareContext<'_>,
            prompt: SystemPrompt,
            next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
        ) -> Result<SystemPrompt, LoomError> {
            self.trace
                .lock()
                .unwrap()
                .push(format!("enter:{}", self.label));
            let result = next.call(prompt).await?;
            self.trace
                .lock()
                .unwrap()
                .push(format!("exit:{}", self.label));
            result
        }
    }

    let trace = Arc::new(Mutex::new(Vec::new()));
    let explicit: Arc<dyn Middleware> = Arc::new(OrderMiddleware {
        label: "explicit",
        trace: Arc::clone(&trace),
    });
    let ext_mw: Arc<dyn Middleware> = Arc::new(OrderMiddleware {
        label: "ext",
        trace: Arc::clone(&trace),
    });
    let extra_mw: Arc<dyn Middleware> = Arc::new(OrderMiddleware {
        label: "extra",
        trace: Arc::clone(&trace),
    });

    let ext = Arc::new(TestExt::new("order-ext").with_middleware_for_points(
        "ext",
        [loom_core::MiddlewarePoint::SystemPrompt],
        ext_mw,
    ));
    let adapter = Arc::new(RecordingAdapter::new(vec![ext]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));

    let hooks = RuntimeHooks::new()
        .with_extra_middleware(extra_mw)
        .with_middleware(MiddlewareLayer::new(
            MiddlewareSlot::Extension,
            "explicit",
            explicit,
        ));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        provider,
        hooks,
        optioned(&env).with_extension_host_spec(spec_with(adapter, source)),
    );

    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    assert_eq!(
        *trace.lock().unwrap(),
        vec![
            "enter:explicit",
            "enter:ext",
            "enter:extra",
            "exit:extra",
            "exit:ext",
            "exit:explicit",
        ]
    );
}
