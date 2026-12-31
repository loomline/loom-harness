mod extension_support;
mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, ContentBlock, Hook, LoomError, Middleware, MiddlewareContext, ModelEvent,
    ModelProvider, ModelRequest, ModelStream, Next, PermissionMode, PromptSection, ToolOrigin,
};
use loom_ext::abi::{SERVICE_SESSION_CONTROL, SessionStartReason};
use loom_ext_host::StaticRustAdapter;
use loom_runtime::{CommandHandler, RuntimeHooks};
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{
    RecordingAdapter, RecordingSource, TestCommand, TestExt, invoke_service, spec_for_ext,
    spec_with,
};
use session_support::{TestEnv, TestTool, custom_provider_config};

struct ExtPromptHook;

#[async_trait]
impl Hook for ExtPromptHook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "extension",
            "Extension",
            "extension hook prompt",
        ));
        Ok(())
    }
}

struct CountingMiddleware {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Middleware for CountingMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        next.call(request).await.unwrap()
    }
}

struct HostCommand;

#[async_trait]
impl CommandHandler for HostCommand {
    fn description(&self) -> &str {
        "host command"
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        Ok(format!("host:{args}"))
    }
}

#[tokio::test]
async fn queued_extension_controls_drop_stale_generations_at_apply_time() {
    let env = TestEnv::new();
    env.api_keys.insert("CUSTOM_API_KEY", "test-key");
    let mut config = custom_provider_config("custom", "anthropic", &["model-a"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let ext = Arc::new(TestExt::new("ext"));
    let options = env
        .options()
        .with_extension_host_spec(spec_for_ext(ext.clone()));
    let resolved = env.resolved(&config, "model-a");
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();

    // Enqueue a control stamped at generation 1, then advance the host to generation 2.
    invoke_service(
        &controller.host,
        "ext",
        1,
        scope.clone(),
        SERVICE_SESSION_CONTROL,
        "shutdown",
        json!({}),
    )
    .await
    .unwrap();
    let adapter = StaticRustAdapter::new().with_extension(ext);
    let source = loom_ext_host::InMemoryExtensionSource::new(adapter.extension_specs());
    controller
        .host
        .reload(&source, scope.clone(), SessionStartReason::Reload)
        .await
        .unwrap();
    assert_eq!(controller.host.current_generation(), 2);

    controller
        .admitter
        .set_last_trigger(session.session_id(), "keep-me");
    session.process_extension_control_requests().await.unwrap();
    assert_eq!(
        controller.admitter.last_trigger(session.session_id()),
        "keep-me",
        "a control issued by the replaced generation must be dropped"
    );

    invoke_service(
        &controller.host,
        "ext",
        2,
        scope,
        SERVICE_SESSION_CONTROL,
        "shutdown",
        json!({}),
    )
    .await
    .unwrap();
    session.process_extension_control_requests().await.unwrap();
    assert_eq!(
        controller.admitter.last_trigger(session.session_id()),
        "user",
        "a current generation control still applies and clears session state"
    );
}

#[tokio::test]
async fn extension_supplies_tools_provider_hooks_commands_and_reload() {
    let env = TestEnv::new();
    let (scripted, model): (Arc<ScriptedProvider>, Arc<dyn ModelProvider>) = {
        let provider = Arc::new(ScriptedProvider::named(
            "ext-provider",
            vec![
                vec![ModelEvent::Message(loom_core::Message::assistant(vec![
                    ContentBlock::tool_call("call-ext", "ext-tool", json!({})),
                ]))],
                vec![ModelEvent::Message(loom_core::Message::assistant_text(
                    "done",
                ))],
            ],
        ));
        (provider.clone(), provider)
    };
    let middleware_calls = Arc::new(AtomicUsize::new(0));
    let include_extra_tool = Arc::new(AtomicBool::new(false));
    let mut requires = extension_support::standard_requires();
    requires.push(loom_ext::abi::MODEL_REQUEST.to_string());
    let ext_v1 = Arc::new(
        TestExt::new("ext-one")
            .with_requires(requires)
            .with_tool(Arc::new(TestTool::new("ext-tool").result("ext-tool:ok")))
            .with_hook(Arc::new(ExtPromptHook))
            .with_middleware_for_points(
                "counting-mw",
                [loom_core::MiddlewarePoint::ModelCall],
                Arc::new(CountingMiddleware {
                    calls: middleware_calls.clone(),
                }),
            )
            .with_provider("custom", model.clone())
            .with_command(Arc::new(TestCommand::new(
                "ext-cmd",
                "extension command",
                "ext",
            ))),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext_v1.clone()]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    source.set_load_errors(vec![loom_ext::abi::ExtensionLoadError {
        extension_id: "ext-one".to_string(),
        runtime_kind: "native".to_string(),
        message: "initial load error".to_string(),
        detail: None,
    }]);

    let hooks = RuntimeHooks::new()
        .with_command_handler("host-cmd", Arc::new(HostCommand))
        .with_scope_metadata_provider(move || {
            let mut metadata = std::collections::BTreeMap::new();
            metadata.insert("host_flag".to_string(), json!(true));
            metadata
        });

    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let resolved = env.resolved(&config, "model-a");
    let options = env.options().with_extension_host_spec(
        spec_with(adapter.clone(), source.clone()).with_capability(loom_ext::abi::MODEL_REQUEST),
    );
    let mut session =
        loom_runtime::RuntimeSession::new(env.paths(), config, resolved, None, options, hooks)
            .unwrap();
    assert_eq!(session.provider().name(), "ext-provider");
    assert_eq!(session.provider_name(), "custom");
    assert!(session.middlewares().len() >= 2);

    let initial_scope = session.main_scope();
    assert_eq!(initial_scope.session_id, session.session_id());
    assert_eq!(initial_scope.model.as_deref(), Some("model-a"));
    assert_eq!(
        initial_scope.host_metadata.get("permission_mode"),
        Some(&json!("bypass"))
    );
    assert_eq!(
        initial_scope.host_metadata.get("host_flag"),
        Some(&json!(true))
    );

    let reason = session
        .run_turn(
            "call extension",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(middleware_calls.load(Ordering::SeqCst), 2);
    let requests = scripted.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("extension hook prompt"), "{system}");
    assert_eq!(
        session.tool_origins().get("ext-tool"),
        Some(&ToolOrigin::Extension("ext-one".into()))
    );
    let projected = session.project().unwrap();
    assert!(projected.iter().any(|message| {
        message.content.iter().any(|block| matches!(
            block,
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: false,
                content,
                ..
            } if tool_call_id == "call-ext"
                && content.iter().any(|inner| matches!(inner, ContentBlock::Text { text } if text == "ext-tool:ok"))
        ))
    }));

    let errors = session.take_extension_errors();
    assert!(
        errors.iter().any(|e| e.contains("initial load error")),
        "{errors:?}"
    );
    assert!(session.take_extension_errors().is_empty());

    let command_names: Vec<String> = session
        .command_infos()
        .into_iter()
        .map(|command| command.name)
        .collect();
    assert_eq!(command_names, vec!["ext-cmd", "host-cmd"]);
    assert_eq!(session.run_command("ext-cmd", "a").await.unwrap(), "ext:a");
    assert_eq!(
        session.run_command("host-cmd", "b").await.unwrap(),
        "host:b"
    );
    let error = session.run_command("unknown", "").await.unwrap_err();
    assert!(error.to_string().contains("unknown command"));

    session
        .set_permission_mode(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .unwrap();
    assert_eq!(
        session.main_scope().host_metadata.get("permission_mode"),
        Some(&json!("accept-edits"))
    );
    session.switch_model("model-b").unwrap();
    assert_eq!(session.main_scope().model.as_deref(), Some("model-b"));
    assert_eq!(session.main_scope().session_id, session.session_id());

    include_extra_tool.store(true, Ordering::SeqCst);
    let ext_v2 = Arc::new(
        TestExt::new("ext-one")
            .with_tool(Arc::new(TestTool::new("ext-tool").result("ext-tool:ok")))
            .with_tool(Arc::new(TestTool::new("reloaded-tool")))
            .with_provider("custom", model)
            .with_command(Arc::new(TestCommand::new(
                "ext-cmd",
                "extension command",
                "ext",
            ))),
    );
    adapter.set_extensions(vec![ext_v2]);
    source.set_specs(adapter.specs());
    assert!(session.reload_extensions());
    assert!(
        session
            .tools()
            .iter()
            .any(|tool| tool.name() == "reloaded-tool")
    );
}

#[tokio::test]
async fn extension_content_drainer_reads_live_session_updates_without_locking_backend() {
    use loom_app_server::SessionBackend;
    use loom_ext::abi::SERVICE_SESSION_LOG;

    let env = TestEnv::new();
    env.api_keys.insert("CUSTOM_API_KEY", "test-key");
    let mut config = custom_provider_config("custom", "anthropic", &["model-a"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let ext = Arc::new(TestExt::new("ext-drain"));
    let options = env.options().with_extension_host_spec(spec_for_ext(ext));
    let resolved = env.resolved(&config, "model-a");
    let session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        None,
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let generation = controller.host.current_generation();
    let backend = loom_runtime::RuntimeSessionBackend::new(session);
    use loom_app_server::ExtensionFacet;
    let drainer = backend
        .extension_content_drainer()
        .expect("backend exposes lock-free extension content drainer");

    let mut scope = backend.session().main_scope();
    let old_id = scope.session_id.clone();

    let entry_1 = invoke_service(
        &controller.host,
        "ext-drain",
        generation,
        scope.clone(),
        SERVICE_SESSION_LOG,
        "append_content",
        json!({ "custom_type": "note", "visibility": "both", "text": "live-1" }),
    )
    .await
    .expect("append_content")["entry_id"]
        .as_str()
        .unwrap()
        .to_string();
    // Drain works via shared handle with no &mut backend access.
    let drained_1 = drainer();
    assert_eq!(drained_1.len(), 1);
    assert_eq!(drained_1[0].0, entry_1);

    // Updating the shared live session id makes the cached drainer follow the new session.
    let new_session_id = backend.store().create().unwrap().id;
    *backend.session().session_id_shared().lock().unwrap() = new_session_id.clone();
    scope.session_id = new_session_id.clone();
    let _old_entry = invoke_service(
        &controller.host,
        "ext-drain",
        generation,
        loom_ext::abi::AbiExecutionScope::root(&old_id),
        SERVICE_SESSION_LOG,
        "append_content",
        json!({ "custom_type": "note", "visibility": "both", "text": "old" }),
    )
    .await
    .expect("append_content old");
    let entry_2 = invoke_service(
        &controller.host,
        "ext-drain",
        generation,
        scope,
        SERVICE_SESSION_LOG,
        "append_content",
        json!({ "custom_type": "note", "visibility": "both", "text": "live-2" }),
    )
    .await
    .expect("append_content new")["entry_id"]
        .as_str()
        .unwrap()
        .to_string();
    let drained_2 = drainer();
    assert_eq!(drained_2.len(), 1);
    assert_eq!(drained_2[0].0, entry_2);
}
