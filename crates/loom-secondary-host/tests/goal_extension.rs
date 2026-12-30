mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Hook, LoomError,
    Message, ModelEvent, PromptSection, Role, Tool, ToolContext, ToolOrigin, ToolResult,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiCommand, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, CommandContext,
    CommandOutcome, EVENT_SUBSCRIBE, ExtensionContribution, ExtensionOrigin, HOOK_REGISTER,
    HostServiceRouter, InputDelivery, InputRequest, LifecycleEvent, RichCommandSpec,
    SERVICE_INPUT_ADMISSION, SERVICE_SESSION_LOG, STATE_WRITE, ServiceCall, TOOL_REGISTER,
    TURN_REQUEST, ToolContribution,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::{ExtensionHostSpec, RuntimeHooks, RuntimeSession};
use loom_session::{EntryKind, SessionEntry};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use support::{
    CapturedSourceContext, HostEnv, RecordingSource, STATE_DIR_NAME, host_config,
    write_host_package,
};

const GOAL_EXTENSION_ID: &str = "goal-ext";
const GOAL_EXTENSION_NAME: &str = "loom-goal";
const CONTINUATION_TEXT: &str = "Continue the active goal.";

#[derive(Clone)]
struct GoalRuntime {
    current: Arc<Mutex<Option<Value>>>,
}

impl GoalRuntime {
    fn new() -> Self {
        Self {
            current: Arc::new(Mutex::new(None)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Value>> {
        self.current
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn current(&self) -> Option<Value> {
        self.lock().clone()
    }

    fn create(&self, title: &str) -> Value {
        let goal = json!({"id": "goal-1", "title": title, "status": "active"});
        *self.lock() = Some(goal.clone());
        goal
    }

    fn update_status(&self, status: &str) -> Option<Value> {
        let mut guard = self.lock();
        let goal = guard.as_mut()?;
        goal["status"] = Value::String(status.to_string());
        Some(goal.clone())
    }
}

#[derive(Clone, Copy)]
enum GoalToolKind {
    Create,
    Get,
    Update,
}

impl GoalToolKind {
    fn name(self) -> &'static str {
        match self {
            Self::Create => "create_goal",
            Self::Get => "get_goal",
            Self::Update => "update_goal",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Create => "Create a durable goal",
            Self::Get => "Read the current goal",
            Self::Update => "Update the current goal status",
        }
    }

    fn parameters(self) -> Value {
        match self {
            Self::Create => json!({
                "type": "object",
                "properties": {"title": {"type": "string"}},
                "required": ["title"]
            }),
            Self::Get => json!({"type": "object"}),
            Self::Update => json!({
                "type": "object",
                "properties": {"status": {"type": "string"}},
                "required": ["status"]
            }),
        }
    }
}

struct GoalTool {
    kind: GoalToolKind,
    goal: GoalRuntime,
    generation: u64,
    active_scope: Arc<Mutex<Option<AbiExecutionScope>>>,
    router: Arc<dyn HostServiceRouter>,
}

impl GoalTool {
    async fn persist(
        &self,
        goal: &Value,
        status_text: String,
        level: &str,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let scope = self
            .active_scope
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| "missing active scope".to_string())?;
        self.router
            .invoke(ServiceCall {
                extension_id: GOAL_EXTENSION_ID.to_string(),
                generation: self.generation,
                scope,
                cancel,
                service: SERVICE_SESSION_LOG.to_string(),
                method: "set_state".to_string(),
                params: json!({
                    "key": "current",
                    "value": goal,
                    "status": {
                        "text": status_text,
                        "level": level,
                    }
                }),
                lease: None,
            })
            .await
            .map(|_| ())
            .map_err(|error| format!("failed to persist goal: {error}"))
    }
}

#[async_trait]
impl Tool for GoalTool {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn description(&self) -> &str {
        self.kind.description()
    }

    fn parameters(&self) -> Value {
        self.kind.parameters()
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        match self.kind {
            GoalToolKind::Create => {
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("unnamed");
                let goal = self.goal.create(title);
                if let Err(error) = self
                    .persist(&goal, format!("goal: {title}"), "info", ctx.cancel)
                    .await
                {
                    return ToolResult::error(error);
                }
                ToolResult::structured(format!("created goal: {title}"), goal)
            }
            GoalToolKind::Get => match self.goal.current() {
                Some(goal) => {
                    let title = goal["title"].as_str().unwrap_or("unnamed");
                    ToolResult::structured(format!("current goal: {title}"), goal)
                }
                None => ToolResult::text("no active goal"),
            },
            GoalToolKind::Update => {
                let status = args
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("updated");
                let Some(goal) = self.goal.update_status(status) else {
                    return ToolResult::error("no active goal to update");
                };
                let title = goal["title"].as_str().unwrap_or("unnamed").to_string();
                if let Err(error) = self
                    .persist(
                        &goal,
                        format!("goal: {title} ({status})"),
                        "success",
                        ctx.cancel,
                    )
                    .await
                {
                    return ToolResult::error(error);
                }
                ToolResult::structured(format!("updated goal: {title} -> {status}"), goal)
            }
        }
    }
}

struct GoalCommand {
    goal: GoalRuntime,
}

#[async_trait]
impl AbiCommand for GoalCommand {
    fn spec(&self) -> RichCommandSpec {
        let mut spec = RichCommandSpec::new("goal");
        spec.description = Some("show goal status".to_string());
        spec
    }

    async fn execute(
        &self,
        _args: &str,
        _ctx: CommandContext,
    ) -> Result<CommandOutcome, LoomError> {
        let output = match self.goal.current() {
            Some(goal) => format!(
                "goal: {} ({})",
                goal["title"].as_str().unwrap_or("unnamed"),
                goal["status"].as_str().unwrap_or("unknown")
            ),
            None => "goal: none".to_string(),
        };
        Ok(CommandOutcome {
            output: Some(output),
            output_mode: None,
        })
    }
}

struct GoalPromptHook;

#[async_trait]
impl Hook for GoalPromptHook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "goal-extension",
            "Goal Extension",
            "Goal tools are available for durable goal tracking.",
        ));
        Ok(())
    }
}

struct GoalExtension {
    goal: GoalRuntime,
    seen: Arc<Mutex<Vec<String>>>,
    continued: AtomicBool,
    active_scope: Arc<Mutex<Option<AbiExecutionScope>>>,
}

impl GoalExtension {
    fn new(
        seen: Arc<Mutex<Vec<String>>>,
        active_scope: Arc<Mutex<Option<AbiExecutionScope>>>,
    ) -> Self {
        Self {
            goal: GoalRuntime::new(),
            seen,
            continued: AtomicBool::new(false),
            active_scope,
        }
    }

    fn active(&self) -> bool {
        self.goal
            .current()
            .and_then(|goal| goal["status"].as_str().map(|status| status == "active"))
            .unwrap_or(false)
    }
}

#[async_trait]
impl NativeExtension for GoalExtension {
    fn id(&self) -> &str {
        GOAL_EXTENSION_ID
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(GOAL_EXTENSION_ID)
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: GOAL_EXTENSION_ID.to_string(),
            name: GOAL_EXTENSION_NAME.to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: vec![
                TOOL_REGISTER.to_string(),
                HOOK_REGISTER.to_string(),
                loom_ext::abi::PROMPT_MODIFY.to_string(),
                COMMAND_REGISTER.to_string(),
                STATE_WRITE.to_string(),
                TURN_REQUEST.to_string(),
                EVENT_SUBSCRIBE.to_string(),
            ],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(1, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(GOAL_EXTENSION_ID, self.origin());
        contrib
            .hooks
            .push(loom_ext::abi::HookContribution::for_point(
                loom_core::HookPoint::PromptAssemble,
                Arc::new(GoalPromptHook),
            ));
        for kind in [
            GoalToolKind::Create,
            GoalToolKind::Get,
            GoalToolKind::Update,
        ] {
            contrib.tools.push(ToolContribution::new(
                self.origin(),
                Arc::new(GoalTool {
                    kind,
                    goal: self.goal.clone(),
                    generation,
                    active_scope: self.active_scope.clone(),
                    router: router.clone(),
                }),
            ));
        }
        contrib.commands.push(Arc::new(GoalCommand {
            goal: self.goal.clone(),
        }));
        Ok(contrib)
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        let event_name = match &event {
            LifecycleEvent::AgentSettled { .. } => "agent_settled",
            _ => return Ok(()),
        };
        self.seen
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(event_name.to_string());
        if !self.active() || self.continued.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let req = InputRequest::new(
            "goal-continuation",
            InputDelivery::StartIfIdle,
            "goal-settled-1",
            AgentInput::text(CONTINUATION_TEXT),
        );
        router
            .invoke(ServiceCall {
                extension_id: GOAL_EXTENSION_ID.to_string(),
                generation,
                scope,
                cancel: CancellationToken::new(),
                service: SERVICE_INPUT_ADMISSION.to_string(),
                method: "request_input".to_string(),
                params: json!({ "request": req }),
                lease: None,
            })
            .await
            .map_err(|error| LoomError::new(loom_core::ErrorKind::Internal, error.to_string()))?;
        Ok(())
    }
}

fn tool_result_texts(events: &[AgentEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error: false,
                ..
            } => Some((
                tool_name.clone(),
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            )),
            _ => None,
        })
        .collect()
}

fn entries_have_tool_result(entries: &[SessionEntry], call_id: &str, expected: &str) -> bool {
    entries.iter().any(|entry| match &entry.kind {
        EntryKind::Message { message } => message.content.iter().any(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: false,
                content,
                ..
            } if tool_call_id == call_id => content
                .iter()
                .any(|inner| matches!(inner, ContentBlock::Text { text } if text == expected)),
            _ => false,
        }),
        _ => false,
    })
}

fn contains_text(message: &Message, expected: &str) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if text.contains(expected)))
}

fn assert_goal_source_context(
    ctx: &CapturedSourceContext,
    env: &HostEnv,
    expected_configs: &std::collections::BTreeMap<String, Value>,
    extra_package: &std::path::Path,
) {
    assert_eq!(ctx.workspace_root, env.workspace);
    assert_eq!(ctx.state_dir, env.workspace.join(STATE_DIR_NAME));
    assert_eq!(ctx.state_dir_name, STATE_DIR_NAME);
    assert_eq!(ctx.config_dir.as_deref(), Some(env.config_dir.as_path()));
    assert_eq!(&ctx.extension_configs, expected_configs);
    assert_eq!(ctx.package_dirs, vec![extra_package.to_path_buf()]);
    assert!(ctx.workspace_trusted);
    assert!(ctx.host_capabilities.supports("tool:register"));
    assert!(ctx.host_capabilities.supports("mode:bypass"));
}

#[tokio::test]
async fn harness_goal_extension_runs_tools_settled_continuation_and_command_surfaces() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(
                "call-create",
                "create_goal",
                json!({"title": "Ship secondary host"}),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-get", "get_goal", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-update", "update_goal", json!({"status": "active"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("goal ready"))],
        vec![ModelEvent::Message(Message::assistant_text(
            "continued goal",
        ))],
    ]));
    let settled_seen = Arc::new(Mutex::new(Vec::new()));
    let active_scope = Arc::new(Mutex::new(None));
    let ext = Arc::new(GoalExtension::new(
        settled_seen.clone(),
        active_scope.clone(),
    ));
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
    let extra_package = write_host_package(&env.dir.path().join("extra-pkg"), "host-pkg");
    let mut config = host_config("host-model", Some("bypass"));
    config.trust_project = true;
    config.extensions.insert(
        GOAL_EXTENSION_ID.to_string(),
        json!({"enabled": true, "mode": "focus"}),
    );
    let expected_configs = config.extensions.clone();
    let spec = ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(source.clone());
    let options = env.options().with_extension_host_spec(spec);
    let hooks = RuntimeHooks::new().with_package_dir(extra_package.clone());
    let mut session: RuntimeSession =
        env.start(config, "host-model", Some(provider.clone()), options, hooks);
    *active_scope.lock().unwrap() = Some(session.main_scope());

    assert_eq!(source.calls(), 1);
    assert!(session.composite_host().is_some());
    assert!(session.extension_controller().is_some());
    let contexts = source.contexts();
    assert_eq!(contexts.len(), 1);
    assert_goal_source_context(&contexts[0], &env, &expected_configs, &extra_package);
    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 1);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, GOAL_EXTENSION_NAME);
    let names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for expected in ["create_goal", "get_goal", "update_goal"] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing tool {expected}: {names:?}"
        );
    }
    assert_eq!(
        session.tool_origins().get("create_goal"),
        Some(&ToolOrigin::Extension(GOAL_EXTENSION_ID.to_string()))
    );
    assert!(
        session
            .command_infos()
            .iter()
            .any(|command| command.name == "goal")
    );
    assert!(session.take_extension_errors().is_empty());

    let mut events = Vec::new();
    let reason = session
        .run_turn("create a goal", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let results = tool_result_texts(&events);
    assert_eq!(
        results,
        vec![
            (
                "create_goal".to_string(),
                "created goal: Ship secondary host".to_string()
            ),
            (
                "get_goal".to_string(),
                "current goal: Ship secondary host".to_string()
            ),
            (
                "update_goal".to_string(),
                "updated goal: Ship secondary host -> active".to_string()
            ),
        ]
    );

    let provider_requests = provider.requests();
    assert_eq!(provider_requests.len(), 4);
    let first = &provider_requests[0];
    let system = first.system.as_deref().unwrap_or_default();
    assert!(
        system.contains("Goal tools are available for durable goal tracking."),
        "{system}"
    );
    let tool_names: Vec<&str> = first.tools.iter().map(|tool| tool.name.as_str()).collect();
    for expected in ["create_goal", "get_goal", "update_goal"] {
        assert!(
            tool_names.contains(&expected),
            "missing request tool {expected}: {tool_names:?}"
        );
    }

    let entries = env.store.entries(session.session_id()).unwrap();
    assert!(entries.iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::Message { message }
            if message.role == Role::User && contains_text(message, "create a goal")
    )));
    assert!(entries_have_tool_result(
        &entries,
        "call-create",
        "created goal: Ship secondary host"
    ));
    assert!(entries_have_tool_result(
        &entries,
        "call-get",
        "current goal: Ship secondary host"
    ));
    assert!(entries_have_tool_result(
        &entries,
        "call-update",
        "updated goal: Ship secondary host -> active"
    ));
    let goal_states: Vec<Value> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::ExtensionState {
                extension,
                key,
                value,
                ..
            } if extension == GOAL_EXTENSION_ID && key == "current" => Some(value.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(goal_states.len(), 2);
    let latest_goal = goal_states.last().unwrap();
    assert_eq!(latest_goal["title"].as_str(), Some("Ship secondary host"));
    assert_eq!(latest_goal["status"].as_str(), Some("active"));
    let projected = session.project().unwrap();
    assert!(projected.iter().any(|message| {
        message.role == Role::Assistant && contains_text(message, "goal ready")
    }));

    let state_updates = session.take_extension_state_updates();
    assert!(state_updates.iter().any(|update| {
        update.extension == GOAL_EXTENSION_ID
            && update.key == "current"
            && update.value["title"].as_str() == Some("Ship secondary host")
    }));
    let command_output = session.run_command("goal", "").await.unwrap();
    assert!(
        command_output.contains("Ship secondary host"),
        "{command_output}"
    );
    assert!(command_output.contains("active"), "{command_output}");

    session
        .notify_settled(Some(AgentEndReason::Completed), None)
        .await;
    assert_eq!(
        settled_seen.lock().unwrap().as_slice(),
        ["agent_settled".to_string()]
    );
    assert_eq!(session.background_work_summary().queued, 1);
    let wake_inputs = session.take_extension_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    assert!(!wake_inputs[0].queue_only);
    assert_eq!(
        wake_inputs[0].input.to_user_message().content,
        vec![ContentBlock::text(CONTINUATION_TEXT)]
    );
    assert_eq!(session.background_work_summary().queued, 0);

    let wake_input = wake_inputs[0].input.clone();
    let reason = session
        .run_wake_turn(wake_input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        session.last_trigger(),
        format!("extension:{GOAL_EXTENSION_ID}")
    );
    let provider_requests = provider.requests();
    assert_eq!(provider_requests.len(), 5);
    let wake_request = &provider_requests[4];
    let wake_user_messages: Vec<&Message> = wake_request
        .messages
        .iter()
        .filter(|message| message.role == Role::User && contains_text(message, CONTINUATION_TEXT))
        .collect();
    assert_eq!(wake_user_messages.len(), 1);

    let entries = env.store.entries(session.session_id()).unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.kind,
                EntryKind::ExtensionInput { extension, .. } if extension == GOAL_EXTENSION_ID
            ))
            .count(),
        1
    );
    assert!(
        !entries.iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Message { message }
                if message.role == Role::User && contains_text(message, CONTINUATION_TEXT)
        )),
        "settled continuation must not append a duplicate plain user message"
    );
    let projected = session.project().unwrap();
    assert_eq!(
        projected
            .iter()
            .filter(
                |message| message.role == Role::User && contains_text(message, CONTINUATION_TEXT)
            )
            .count(),
        1
    );
    assert!(projected.iter().any(|message| {
        message.role == Role::Assistant && contains_text(message, "continued goal")
    }));
}
