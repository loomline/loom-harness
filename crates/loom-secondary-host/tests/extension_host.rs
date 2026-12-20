mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, ContentBlock, Hook, LoomError, Middleware, ModelEvent, ModelProvider, Tool,
    ToolOrigin,
};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, Generation, HostCapabilities,
    NestedToolExecutor, ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_resources::ResourceDiscoveryHook;
use loom_runtime::{RuntimeConfig, RuntimeHooks, SessionOptions};
use loom_testing::ScriptedProvider;
use serde_json::json;
use support::{CountingMiddleware, HostEnv, HostPromptHook, HostTool, host_config};

struct FakeScoped {
    middleware_calls: Arc<AtomicUsize>,
}

impl ScopedExtensionRuntime for FakeScoped {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(HostTool::new("ext-tool", "ext-tool:ok"))]
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        vec![(
            Arc::new(HostTool::new("ext-tool", "ext-tool:ok")),
            ToolOrigin::Extension("fake-ext".to_string()),
        )]
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        vec![Arc::new(HostPromptHook)]
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(CountingMiddleware {
            calls: self.middleware_calls.clone(),
        })]
    }
}

struct FakeHost {
    snapshot: Arc<ExtensionSnapshot>,
    middleware_calls: Arc<AtomicUsize>,
}

impl FakeHost {
    fn new(middleware_calls: Arc<AtomicUsize>) -> Self {
        Self {
            snapshot: Arc::new(ExtensionSnapshot::empty(Generation::new(7))),
            middleware_calls,
        }
    }
}

#[async_trait]
impl ExtensionRuntimeHost for FakeHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        vec![ExtensionHostInfo {
            id: "fake-ext".to_string(),
            name: "fake-ext".to_string(),
            version: "1.0.0".to_string(),
            source: "fake".to_string(),
            api_version: Some("1".to_string()),
            capabilities: vec!["tool:register".to_string()],
            errors: Vec::new(),
        }]
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        Vec::new()
    }

    fn host_capabilities(&self) -> HostCapabilities {
        HostCapabilities::standard()
    }

    fn set_session_scope(&self, _session_id: String, _scope: ExecutionScope) {}

    fn clear_ephemeral(&self) {}

    fn session_start(&self, _reason: SessionStartReason) -> Result<(), LoomError> {
        Ok(())
    }

    fn session_shutdown(&self, _reason: SessionShutdownReason) -> Result<(), LoomError> {
        Ok(())
    }

    fn reload_if_changed(&self) -> bool {
        false
    }

    fn reload(&self) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn reload_with_package_dirs(
        &self,
        _package_dirs: Vec<PathBuf>,
        _host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        self.snapshot.clone()
    }

    fn scoped(&self, _scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        Arc::new(FakeScoped {
            middleware_calls: self.middleware_calls.clone(),
        })
    }

    fn scoped_with_nested_executor(
        &self,
        _scope: ExecutionScope,
        _executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        self.scoped(_scope)
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        Vec::new()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        vec![CommandInfo {
            name: "ext-cmd".to_string(),
            description: "fake extension command".to_string(),
        }]
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        _scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        if name == "ext-cmd" {
            Ok(Some(format!("ext:{args}")))
        } else {
            Ok(None)
        }
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        Vec::new()
    }
}

struct FakeFactory {
    host: Arc<FakeHost>,
    created: Arc<AtomicUsize>,
}

impl ExtensionHostFactory for FakeFactory {
    fn create(
        &self,
        _request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(self.host.clone() as Arc<dyn ExtensionRuntimeHost>)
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
    let created = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(FakeHost::new(middleware_calls.clone()));
    let factory = Arc::new(FakeFactory {
        host,
        created: created.clone(),
    });
    let options = env.options().with_extension_host_factory(factory);
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider.clone()),
        options,
        RuntimeHooks::new(),
    );

    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert!(session.extension_host().is_some());
    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 7);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "fake-ext");
    assert_eq!(infos[0].version, "1.0.0");
    assert_eq!(
        session.tool_origins().get("ext-tool"),
        Some(&ToolOrigin::Extension("fake-ext".to_string()))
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
    NoFactory,
    WithoutExtensions,
    ConfigDisabled,
}

#[tokio::test]
async fn scripted_tool_turn_completes_without_extension_host() {
    for case in [
        DisabledCase::NoFactory,
        DisabledCase::WithoutExtensions,
        DisabledCase::ConfigDisabled,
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
        let created = Arc::new(AtomicUsize::new(0));
        let host = Arc::new(FakeHost::new(middleware_calls));
        let factory = Arc::new(FakeFactory {
            host,
            created: created.clone(),
        });
        let mut config: RuntimeConfig = host_config("host-model", Some("bypass"));
        let options: SessionOptions = match case {
            DisabledCase::NoFactory => env.options(),
            DisabledCase::WithoutExtensions => env
                .options()
                .with_extension_host_factory(factory.clone())
                .without_extensions(),
            DisabledCase::ConfigDisabled => {
                config.extensions_enabled = Some(false);
                env.options().with_extension_host_factory(factory.clone())
            }
        };
        let hooks =
            RuntimeHooks::new().with_tool(Arc::new(HostTool::new("host-tool", "host-tool:ok")));
        let mut session = env.start(config, "host-model", Some(provider), options, hooks);

        assert_eq!(created.load(Ordering::SeqCst), 0);
        assert!(session.extension_host().is_none());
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
