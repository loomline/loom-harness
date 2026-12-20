mod session_support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, ContentBlock, Hook, HookRegistry, LoomError, Middleware, ModelCallNext,
    ModelEvent, ModelProvider, ModelRequest, ModelStream, PermissionMode, PromptSection, Tool,
    ToolOrigin,
};
use loom_ext::{CommandInfo, ExecutionScope};
use loom_runtime::{CommandHandler, RuntimeHooks, SessionExtensionProvider, SimplePlanState};
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, TestTool, custom_provider_config};

struct ExtPromptHook;

#[async_trait]
impl Hook for ExtPromptHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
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
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        next(request).await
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

struct ExtState {
    errors: Mutex<Vec<String>>,
    scopes: Mutex<Vec<ExecutionScope>>,
    include_extra_tool: AtomicBool,
    pending_reload: AtomicBool,
    middleware_calls: Arc<AtomicUsize>,
}

struct ExtProvider {
    state: Arc<ExtState>,
    model: Arc<dyn ModelProvider>,
}

#[async_trait]
impl SessionExtensionProvider for ExtProvider {
    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let mut tools: Vec<(Arc<dyn Tool>, ToolOrigin)> = vec![(
            Arc::new(TestTool::new("ext-tool").result("ext-tool:ok")),
            ToolOrigin::Extension("ext-one".into()),
        )];
        if self.state.include_extra_tool.load(Ordering::SeqCst) {
            tools.push((
                Arc::new(TestTool::new("reloaded-tool")),
                ToolOrigin::Extension("ext-one".into()),
            ));
        }
        tools
    }

    fn hooks(&self) -> HookRegistry {
        let mut hooks = HookRegistry::new();
        hooks.add(Arc::new(ExtPromptHook));
        hooks
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        vec![Arc::new(CountingMiddleware {
            calls: self.state.middleware_calls.clone(),
        })]
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        vec![("custom".to_string(), self.model.clone())]
    }

    fn commands(&self) -> Vec<CommandInfo> {
        vec![CommandInfo {
            name: "ext-cmd".to_string(),
            description: "extension command".to_string(),
        }]
    }

    fn take_errors(&self) -> Vec<String> {
        std::mem::take(&mut *self.state.errors.lock().unwrap())
    }

    fn reload(&self) -> Result<bool, LoomError> {
        if self.state.pending_reload.swap(false, Ordering::SeqCst) {
            self.state.include_extra_tool.store(true, Ordering::SeqCst);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn update_scope(&self, scope: &ExecutionScope) {
        self.state.scopes.lock().unwrap().push(scope.clone());
    }

    async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        if name == "ext-cmd" {
            Ok(Some(format!("ext:{args}")))
        } else {
            Ok(None)
        }
    }
}

#[tokio::test]
async fn extension_provider_supplies_tools_provider_hooks_commands_and_reload() {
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
    let state = Arc::new(ExtState {
        errors: Mutex::new(vec!["initial load error".to_string()]),
        scopes: Mutex::new(Vec::new()),
        include_extra_tool: AtomicBool::new(false),
        pending_reload: AtomicBool::new(false),
        middleware_calls: Arc::new(AtomicUsize::new(0)),
    });
    let extension_provider: Arc<dyn SessionExtensionProvider> = Arc::new(ExtProvider {
        state: state.clone(),
        model,
    });
    let plan = SimplePlanState::shared();
    let hooks = RuntimeHooks::new()
        .with_extension_provider(extension_provider)
        .with_command_handler("host-cmd", Arc::new(HostCommand))
        .with_plan_state(plan.clone());

    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let mut session = env.start(config, "model-a", None, hooks);
    assert_eq!(session.provider().name(), "ext-provider");
    assert_eq!(session.provider_name(), "custom");
    assert!(session.middlewares().len() >= 2);

    let initial_scope = state.scopes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(initial_scope.session_id, session.session_id());
    assert_eq!(initial_scope.model.as_deref(), Some("model-a"));
    assert_eq!(
        initial_scope.host.get("permission_mode"),
        Some(&json!("bypass"))
    );
    assert_eq!(initial_scope.host.get("plan_mode"), Some(&json!(false)));

    let reason = session
        .run_turn(
            "call extension",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(state.middleware_calls.load(Ordering::SeqCst), 2);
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

    assert_eq!(
        session.take_extension_errors(),
        vec!["initial load error".to_string()]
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

    session.set_plan_mode(true).unwrap();
    let scope = state.scopes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(scope.host.get("plan_mode"), Some(&json!(true)));
    session
        .set_permission_mode(PermissionMode::new(PermissionMode::ACCEPT_EDITS))
        .unwrap();
    let scope = state.scopes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        scope.host.get("permission_mode"),
        Some(&json!("accept-edits"))
    );
    session.switch_model("model-b").unwrap();
    let scope = state.scopes.lock().unwrap().last().cloned().unwrap();
    assert_eq!(scope.model.as_deref(), Some("model-b"));
    assert_eq!(scope.session_id, session.session_id());

    state.pending_reload.store(true, Ordering::SeqCst);
    assert!(session.reload_extensions());
    assert!(
        session
            .tools()
            .iter()
            .any(|tool| tool.name() == "reloaded-tool")
    );
    assert!(!session.reload_extensions());
}
