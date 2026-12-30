mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{AgentEndReason, ContentBlock, LoomError, ModelEvent};
use loom_ext::abi::{
    AbiCommand, AbiExecutionScope, AbiManifest, CommandContext, CommandOutcome,
    ExtensionContribution, ExtensionOrigin, HostServiceRouter, LifecycleEvent, NamedMiddleware,
    RichCommandSpec, ToolContribution,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_runtime::{ExtensionHostSpec, RuntimeConfig, RuntimeHooks, SessionOptions};
use loom_testing::ScriptedProvider;
use serde_json::json;
use support::{
    CountingMiddleware, HostEnv, HostPromptHook, HostTool, RecordingSource, STATE_DIR_NAME,
    abi_manifest, execution_scope, host_config, write_host_package,
};

struct FakeCommand;

#[async_trait]
impl AbiCommand for FakeCommand {
    fn spec(&self) -> RichCommandSpec {
        let mut spec = RichCommandSpec::new("ext-cmd");
        spec.description = Some("fake extension command".to_string());
        spec
    }

    async fn execute(&self, args: &str, _ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        Ok(CommandOutcome {
            output: Some(format!("ext:{args}")),
            output_mode: None,
        })
    }
}

struct FakeExtension {
    middleware_calls: Arc<AtomicUsize>,
    build_calls: Arc<AtomicUsize>,
    lifecycle_calls: Arc<AtomicUsize>,
}

impl FakeExtension {
    fn new(middleware_calls: Arc<AtomicUsize>) -> Self {
        Self {
            middleware_calls,
            build_calls: Arc::new(AtomicUsize::new(0)),
            lifecycle_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn calls(&self) -> usize {
        self.build_calls.load(Ordering::SeqCst) + self.lifecycle_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl NativeExtension for FakeExtension {
    fn id(&self) -> &str {
        "fake-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("fake-ext")
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = abi_manifest("fake-ext", "native");
        manifest
            .requires
            .push(loom_ext::abi::MODEL_REQUEST.to_string());
        manifest
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        let mut contrib = ExtensionContribution::new("fake-ext", self.origin());
        contrib.tools.push(ToolContribution::new(
            self.origin(),
            Arc::new(HostTool::new("ext-tool", "ext-tool:ok")),
        ));
        contrib
            .hooks
            .push(loom_ext::abi::HookContribution::for_point(
                loom_core::HookPoint::PromptAssemble,
                Arc::new(HostPromptHook),
            ));
        contrib.middlewares.push(NamedMiddleware::for_points(
            "counting",
            [loom_core::MiddlewarePoint::ModelCall],
            Arc::new(CountingMiddleware {
                calls: self.middleware_calls.clone(),
            }),
        ));
        contrib.commands.push(Arc::new(FakeCommand));
        Ok(contrib)
    }

    async fn on_lifecycle(
        &self,
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
        _generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.lifecycle_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn injected_extension_host_supplies_tool_hook_middleware_and_command() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant(vec![
            ContentBlock::tool_call("call-ext", "ext-tool", json!({})),
        ]))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "done",
        ))],
    ]));
    let middleware_calls = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(FakeExtension::new(middleware_calls.clone()));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext.clone()));
    let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
    let extra_package = write_host_package(&env.dir.path().join("extra-pkg"), "host-pkg");
    let mut config = host_config("host-model", Some("bypass"));
    config.trust_project = true;
    config.extensions.insert(
        "fake-ext".to_string(),
        json!({"enabled": true, "mode": "fast"}),
    );
    let spec = ExtensionHostSpec::new()
        .with_capability(loom_ext::abi::MODEL_REQUEST)
        .with_adapter(adapter)
        .with_source(source.clone());
    let options = env.options().with_extension_host_spec(spec);
    let hooks = RuntimeHooks::new().with_package_dir(extra_package.clone());
    let mut session = env.start(
        config.clone(),
        "host-model",
        Some(provider.clone()),
        options,
        hooks,
    );

    assert_eq!(source.calls(), 1);
    assert!(session.composite_host().is_some());
    assert!(session.extension_controller().is_some());
    assert!(
        session.resources().skill("host-pkg-skill").is_some(),
        "extra package resources must merge into the session"
    );
    let contexts = source.contexts();
    assert_eq!(contexts.len(), 1);
    let ctx = &contexts[0];
    assert_eq!(ctx.workspace_root, env.workspace);
    assert_eq!(ctx.state_dir, env.workspace.join(STATE_DIR_NAME));
    assert_eq!(ctx.state_dir_name, STATE_DIR_NAME);
    assert_eq!(ctx.config_dir.as_deref(), Some(env.config_dir.as_path()));
    assert_eq!(ctx.extension_configs, config.extensions);
    assert_eq!(ctx.package_dirs, vec![extra_package]);
    assert!(ctx.workspace_trusted);
    assert!(ctx.host_capabilities.supports("tool:register"));
    assert!(ctx.host_capabilities.supports("mode:bypass"));

    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 1);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "fake-ext");
    assert_eq!(infos[0].version, "1.0.0");
    assert_eq!(
        session.tool_origins().get("ext-tool"),
        Some(&loom_core::ToolOrigin::Extension("fake-ext".to_string()))
    );
    assert!(
        session
            .command_infos()
            .iter()
            .any(|command| command.name == "ext-cmd")
    );
    assert_eq!(
        session.run_command("ext-cmd", "hello").await.unwrap(),
        "ext:hello"
    );
    assert!(session.take_extension_errors().is_empty());

    let mut events = Vec::new();
    let reason = session
        .run_turn(
            "use extension tool",
            loom_core::CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        loom_core::AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error: false,
            ..
        } if tool_name == "ext-tool"
            && result.content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "ext-tool:ok"))
    )));
    assert_eq!(middleware_calls.load(Ordering::SeqCst), 2);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("secondary host hook prompt"), "{system}");
    assert!(session.project().unwrap().iter().any(|message| {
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
}

enum DisabledCase {
    NoSpec,
    WithoutExtensions,
    ConfigDisabled,
    ConfigMapDisabled,
}

#[tokio::test]
async fn scripted_tool_turn_completes_without_extension_host() {
    for case in [
        DisabledCase::NoSpec,
        DisabledCase::WithoutExtensions,
        DisabledCase::ConfigDisabled,
        DisabledCase::ConfigMapDisabled,
    ] {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(loom_core::Message::assistant(vec![
                ContentBlock::tool_call("call-host", "host-tool", json!({})),
            ]))],
            vec![ModelEvent::Message(loom_core::Message::assistant_text(
                "done",
            ))],
        ]));
        let middleware_calls = Arc::new(AtomicUsize::new(0));
        let ext = Arc::new(FakeExtension::new(middleware_calls));
        let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext.clone()));
        let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
        let spec = ExtensionHostSpec::new()
            .with_adapter(adapter)
            .with_source(source.clone());
        let mut config: RuntimeConfig = host_config("host-model", Some("bypass"));
        let options: SessionOptions = match case {
            DisabledCase::NoSpec => env.options(),
            DisabledCase::WithoutExtensions => env
                .options()
                .with_extension_host_spec(spec)
                .without_extensions(),
            DisabledCase::ConfigDisabled => {
                config.extensions_enabled = Some(false);
                env.options().with_extension_host_spec(spec)
            }
            DisabledCase::ConfigMapDisabled => {
                config
                    .extensions
                    .insert("enabled".to_string(), json!(false));
                env.options().with_extension_host_spec(spec)
            }
        };
        let hooks =
            RuntimeHooks::new().with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
        let mut session = env.start(config, "host-model", Some(provider), options, hooks);

        assert_eq!(source.calls(), 0);
        assert!(source.contexts().is_empty());
        assert_eq!(ext.calls(), 0);
        assert!(session.composite_host().is_none());
        assert!(session.extension_controller().is_none());
        assert_eq!(session.extension_infos(), (0, Vec::new()));
        assert!(session.extension_commands().is_empty());
        assert!(
            !session
                .command_infos()
                .iter()
                .any(|command| command.name == "ext-cmd")
        );

        let mut events = Vec::new();
        let reason = session
            .run_turn(
                "run host tool",
                loom_core::CancellationToken::new(),
                &mut |event| events.push(event.clone()),
            )
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert!(events.iter().any(|event| matches!(
            event,
            loom_core::AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error: false,
                ..
            } if tool_name == "host-tool"
                && result.content.iter().any(|block| matches!(block, ContentBlock::Text { text } if text == "host-tool:ok"))
        )));
    }
}

#[tokio::test]
async fn preloaded_composite_host_is_first_class_and_disabled_safely() {
    let env = HostEnv::new();
    let ext = Arc::new(FakeExtension::new(Arc::new(AtomicUsize::new(0))));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext.clone()));
    let composite = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter.clone())
            .with_capabilities(
                loom_ext::abi::HostCapabilities::standard()
                    .with_capability(loom_ext::abi::MODEL_REQUEST)
                    .tokens()
                    .iter()
                    .map(str::to_string),
            )
            .build(),
    );
    composite
        .load(
            &InMemoryExtensionSource::new(adapter.extension_specs()),
            execution_scope("placeholder"),
        )
        .await
        .unwrap();

    let hooks = RuntimeHooks::new().with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider),
        env.options().with_composite_host(composite.clone()),
        hooks,
    );
    assert!(session.composite_host().is_some());
    assert!(session.extension_controller().is_none());
    let names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(names.iter().any(|name| name == "ext-tool"), "{names:?}");
    assert!(
        session
            .extension_infos()
            .1
            .iter()
            .any(|info| info.name == "fake-ext")
    );
    assert!(ext.calls() > 0);
    session.shutdown();

    for options in [
        env.options()
            .with_composite_host(composite.clone())
            .without_extensions(),
        env.options()
            .with_composite_host(composite.clone())
            .with_extension_host(None),
    ] {
        let hooks =
            RuntimeHooks::new().with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
        let mut session = env.start(
            host_config("host-model", Some("bypass")),
            "host-model",
            Some(Arc::new(ScriptedProvider::new(vec![vec![
                ModelEvent::Message(loom_core::Message::assistant_text("ok")),
            ]]))),
            options,
            hooks,
        );
        assert!(session.composite_host().is_none());
        let names: Vec<String> = session
            .tools()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert!(!names.iter().any(|name| name == "ext-tool"), "{names:?}");
        assert!(session.extension_infos().1.is_empty());
        let reason = session
            .run_turn(
                "run host tool",
                loom_core::CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
    }
}
