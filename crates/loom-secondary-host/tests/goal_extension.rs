mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Hook, LoomError,
    Message, ModelEvent, PromptSection, Role, Tool, ToolContext, ToolOrigin, ToolResult,
};
use loom_ext::{
    CommandContext, CommandHandler, ExtensionContext, ExtensionEvent, ExtensionHostRequest,
    ExtensionStateLevel, ExtensionStateStatus, InputDelivery, RegisteredCommand,
    RuntimeInputRequest, SettledHandler,
};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_session::{EntryKind, SessionEntry};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use support::{
    CapturedHostRequest, HostEnv, STATE_DIR_NAME, SnapshotFactory,
    extension_host_with_request_sinks, extension_manifest, host_config, write_host_package,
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
    context: ExtensionContext,
}

impl GoalTool {
    fn persist(&self, goal: &Value, status: ExtensionStateStatus) -> Result<(), String> {
        self.context
            .append_state("current", goal.clone(), Some(status))
            .map(|_| ())
            .map_err(|error| format!("failed to persist goal: {}", error.message))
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

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        match self.kind {
            GoalToolKind::Create => {
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("unnamed");
                let goal = self.goal.create(title);
                if let Err(error) = self.persist(
                    &goal,
                    ExtensionStateStatus {
                        text: format!("goal: {title}"),
                        level: ExtensionStateLevel::Info,
                    },
                ) {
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
                if let Err(error) = self.persist(
                    &goal,
                    ExtensionStateStatus {
                        text: format!("goal: {title} ({status})"),
                        level: ExtensionStateLevel::Success,
                    },
                ) {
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
impl CommandHandler for GoalCommand {
    async fn execute(&self, _args: &str, _ctx: &CommandContext) -> Result<String, LoomError> {
        Ok(match self.goal.current() {
            Some(goal) => format!(
                "goal: {} ({})",
                goal["title"].as_str().unwrap_or("unnamed"),
                goal["status"].as_str().unwrap_or("unknown")
            ),
            None => "goal: none".to_string(),
        })
    }
}

struct GoalPromptHook;

#[async_trait]
impl Hook for GoalPromptHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "goal-extension",
            "Goal Extension",
            "Goal tools are available for durable goal tracking.",
        ));
        Ok(())
    }
}

struct GoalSettled {
    goal: GoalRuntime,
    seen: Arc<Mutex<Vec<String>>>,
    continued: AtomicBool,
}

impl GoalSettled {
    fn active(&self) -> bool {
        self.goal
            .current()
            .and_then(|goal| goal["status"].as_str().map(|status| status == "active"))
            .unwrap_or(false)
    }
}

#[async_trait]
impl SettledHandler for GoalSettled {
    async fn on_settled(
        &self,
        event: &ExtensionEvent,
        _ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        self.seen
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(event.kind().as_str().to_string());
        if !self.active() || self.continued.swap(true, Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(RuntimeInputRequest::new(
            "goal-continuation",
            InputDelivery::StartIfIdle,
            "goal-settled-1",
            AgentInput::text(CONTINUATION_TEXT),
        )))
    }
}

fn build_goal_snapshot(
    request: &ExtensionHostRequest,
    seen: Arc<Mutex<Vec<String>>>,
) -> Arc<loom_ext::ExtensionSnapshot> {
    let goal = GoalRuntime::new();
    let host = extension_host_with_request_sinks(request);
    let mut builder = host.begin_generation();
    {
        let mut api = builder
            .begin_extension(GOAL_EXTENSION_ID, extension_manifest(GOAL_EXTENSION_NAME))
            .unwrap();
        let context = api.context().clone();
        api.register_hook(Arc::new(GoalPromptHook)).unwrap();
        for kind in [
            GoalToolKind::Create,
            GoalToolKind::Get,
            GoalToolKind::Update,
        ] {
            api.register_tool(Arc::new(GoalTool {
                kind,
                goal: goal.clone(),
                context: context.clone(),
            }))
            .unwrap();
        }
        api.register_command(RegisteredCommand::new(
            "goal",
            "show goal status",
            Arc::new(GoalCommand { goal: goal.clone() }),
        ))
        .unwrap();
        api.on_settled(Arc::new(GoalSettled {
            goal,
            seen,
            continued: AtomicBool::new(false),
        }))
        .unwrap();
    }
    builder.publish().unwrap()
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
        .any(|block| matches!(block, ContentBlock::Text { text } if text == expected))
}

async fn start_goal_session(
    env: &HostEnv,
    provider: Arc<ScriptedProvider>,
    factory: Arc<SnapshotFactory>,
    config: loom_runtime::RuntimeConfig,
    extra_package: std::path::PathBuf,
) -> RuntimeSession {
    let options = env.options().with_extension_host_factory(factory.clone());
    let hooks = RuntimeHooks::new().with_package_dir(extra_package);
    env.start(config, "host-model", Some(provider), options, hooks)
}

fn assert_goal_factory_request(
    request: &CapturedHostRequest,
    env: &HostEnv,
    session: &RuntimeSession,
    expected_configs: &std::collections::BTreeMap<String, Value>,
    extra_package: &std::path::Path,
) {
    assert_eq!(request.workspace_root, env.workspace);
    assert_eq!(request.state_dir, env.workspace.join(STATE_DIR_NAME));
    assert_eq!(request.state_dir_name, STATE_DIR_NAME);
    assert_eq!(
        request.config_dir.as_deref(),
        Some(env.config_dir.as_path())
    );
    assert_eq!(request.session_id, session.session_id());
    assert_eq!(&request.extension_configs, expected_configs);
    assert_eq!(request.package_dirs, vec![extra_package.to_path_buf()]);
    assert!(request.workspace_trusted);
    assert!(request.host_capabilities.supports("tool:register"));
    assert!(request.host_capabilities.supports("mode:bypass"));
    assert!(request.has_entry_sink);
    assert!(request.has_ui_descriptor_sink);
    assert!(request.has_input_sink);
    assert!(request.has_model_job_sink);
    assert!(request.has_nested_tool_executor);
    assert!(request.has_session_control_sink);
    assert!(request.has_bus_sink);
    assert!(request.has_cache_sink);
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
    let seen = settled_seen.clone();
    let factory = Arc::new(SnapshotFactory::new(move |request| {
        build_goal_snapshot(request, seen.clone())
    }));
    let extra_package = write_host_package(&env.dir.path().join("extra-pkg"), "host-pkg");
    let mut config = host_config("host-model", Some("bypass"));
    config.trust_project = true;
    config.extensions.insert(
        GOAL_EXTENSION_ID.to_string(),
        json!({"enabled": true, "mode": "focus"}),
    );
    let expected_configs = config.extensions.clone();
    let mut session = start_goal_session(
        &env,
        provider.clone(),
        factory.clone(),
        config,
        extra_package.clone(),
    )
    .await;

    assert_eq!(factory.created(), 1);
    assert!(session.extension_host().is_some());
    let requests = factory.requests();
    assert_eq!(requests.len(), 1);
    assert_goal_factory_request(
        &requests[0],
        &env,
        &session,
        &expected_configs,
        &extra_package,
    );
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
        session.extension_runtime().last_trigger(),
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
