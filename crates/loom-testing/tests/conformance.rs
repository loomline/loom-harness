//! Conformance checks for secondary-development SDK surfaces: extension
//! generations and lifecycle, scoped child attribution, protocol capability
//! negotiation, and in-memory fixture integration.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    AgentInput, CancellationToken, LoomError, Message, ModelEvent, ModelProvider, ModelRequest,
    Role, Tool, ToolContext, ToolResult,
};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, BusHandler, CommandContext, CommandHandler, EntrySink,
    EventHandler, EventKind, ExecutionScope, Extension, ExtensionApi, ExtensionContext,
    ExtensionEvent, ExtensionManifest, ExtensionStateLevel, ExtensionStateStatus,
    ExtensionUiAction, ExtensionUiResponse, InputDelivery, RegisteredCommand, RegistrationHandle,
    RuntimeInputRequest, STANDARD_CAPABILITIES, SessionShutdownReason, SessionStartReason,
    SettledHandler, UiDocument, UiNode, publish_bus_event,
};
use loom_protocol::{
    ActiveTurn, ClientInfo, ClientUiCapabilities, ContextUsage, ExtensionStateLevel as WireLevel,
    ExtensionStateSnapshot, ExtensionStateStatus as WireStatus, InitializeParams, InitializeResult,
    MessageDelta, PROTOCOL_VERSION, ServerCapabilities, ServerInfo, SessionEvent,
    SessionEventParams, SessionInfo, SessionPlanState, SessionStatus, SessionUsageSummary,
    Snapshot, SnapshotMessage, StreamingCapabilities, UiCspPolicy, UiDescriptor, UiDescriptorLevel,
    UiDescriptorProgress, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration,
    UiResourcePermission, UiSlot, WorkspaceInfo, methods, parse_client_ui_capabilities,
    validate_ui_descriptor, validate_ui_render_descriptor, validate_ui_resource_declaration,
};
use loom_session::entry::{EntryKind, ExtensionStateLevel as SessionStateLevel};
use loom_session::store::SessionStore;
use loom_testing::{MemorySessionStore, MockUiBroker, MockUiCall, ScriptedProvider};
use serde_json::{Value, json};

mod support;
use support::SessionEntrySink;

fn manifest(name: &str) -> ExtensionManifest {
    ExtensionManifest {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: STANDARD_CAPABILITIES
            .iter()
            .map(|token| token.to_string())
            .collect(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

fn scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: Some("parent-session".to_string()),
        agent_kind: AgentKind::Main,
        model: Some("model-main".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(false)),
        ]),
    }
}

fn child_scope() -> ExecutionScope {
    ExecutionScope {
        session_id: "child-session".to_string(),
        agent_id: "child-agent".to_string(),
        parent_session_id: Some("root-session".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("model-child".to_string()),
        trigger: Some("subagent".to_string()),
        background_work: BackgroundWorkSummary {
            active: 2,
            queued: 1,
        },
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
    }
}

fn describe_scope(scope: Option<&ExecutionScope>) -> String {
    let Some(scope) = scope else {
        return "none".to_string();
    };
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        scope.session_id,
        scope.agent_id,
        scope.parent_session_id.as_deref().unwrap_or("none"),
        match scope.agent_kind {
            AgentKind::Main => "main",
            AgentKind::Subagent => "subagent",
        },
        scope.model.as_deref().unwrap_or("none"),
        scope.host_str("permission_mode").unwrap_or("none"),
        scope.host_bool("plan_mode").unwrap_or(false),
        scope.trigger.as_deref().unwrap_or("none"),
        scope.background_work.active,
        scope.background_work.queued,
    )
}

struct NamedTool {
    name: String,
}

#[async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "conformance tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("tool:{}", self.name))
    }
}

struct StaleCheckCommand;

#[async_trait]
impl CommandHandler for StaleCheckCommand {
    async fn execute(&self, _args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        ctx.append_entry("conf", json!({ "generation": ctx.generation().get() }))
    }
}

struct LifecycleExtension {
    log: Arc<Mutex<Vec<String>>>,
    handle: Arc<Mutex<Option<RegistrationHandle>>>,
}

#[async_trait]
impl Extension for LifecycleExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        let handle = api.register_tool(Arc::new(NamedTool {
            name: "ext_tool".to_string(),
        }))?;
        *self.handle.lock().unwrap() = Some(handle);
        api.register_command(RegisteredCommand::new(
            "stale_check",
            "appends an entry",
            Arc::new(StaleCheckCommand),
        ))?;
        Ok(())
    }

    async fn session_start(&mut self, ctx: &ExtensionContext) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "start:{}:g{}",
            ctx.extension_id(),
            ctx.generation()
        ));
        Ok(())
    }

    async fn session_shutdown(
        &mut self,
        reason: SessionShutdownReason,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "shutdown:{reason:?}:{}:g{}",
            ctx.extension_id(),
            ctx.generation()
        ));
        Ok(())
    }
}

#[tokio::test]
async fn extension_generation_reload_stale_handles_and_lifecycle() {
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    assert_eq!(session.id, "session-1");
    let sink: Arc<dyn EntrySink> = Arc::new(SessionEntrySink::new(store.clone(), &session.id));
    let host = loom_ext::ExtensionHost::default().with_entry_sink(sink);
    let log = Arc::new(Mutex::new(Vec::new()));
    let handle_slot = Arc::new(Mutex::new(None));

    let mut first = host.begin_generation();
    let gen1 = first.generation();
    first
        .add_extension(
            "lifecycle",
            manifest("lifecycle"),
            LifecycleExtension {
                log: Arc::clone(&log),
                handle: Arc::clone(&handle_slot),
            },
        )
        .await
        .unwrap();
    let snapshot1 = first.publish().unwrap();
    assert_eq!(host.generation(), gen1);
    assert_eq!(snapshot1.tools().len(), 1);
    assert_eq!(
        snapshot1.run_command("stale_check", "").await.unwrap(),
        Some("entry-1".to_string())
    );
    snapshot1
        .run_session_start(SessionStartReason::Initial)
        .await
        .unwrap();
    snapshot1
        .run_session_shutdown(SessionShutdownReason::Reload)
        .await
        .unwrap();
    assert_eq!(
        log.lock().unwrap().clone(),
        vec![
            format!("start:lifecycle:g{}", gen1.get()),
            format!("shutdown:Reload:lifecycle:g{}", gen1.get()),
        ]
    );

    let handle = handle_slot.lock().unwrap().take().unwrap();
    let mut second = host.begin_generation();
    let gen2 = second.generation();
    assert!(gen2 > gen1);
    let stale = second.unregister(handle).unwrap_err();
    assert!(
        stale.to_string().contains("stale extension generation"),
        "{stale}"
    );
    let stale_write = snapshot1.run_command("stale_check", "").await.unwrap_err();
    assert!(
        stale_write
            .to_string()
            .contains("stale extension generation"),
        "{stale_write}"
    );
    second
        .add_extension(
            "lifecycle",
            manifest("lifecycle"),
            LifecycleExtension {
                log: Arc::clone(&log),
                handle: Arc::new(Mutex::new(None)),
            },
        )
        .await
        .unwrap();
    let snapshot2 = second.publish().unwrap();
    assert_eq!(host.generation(), gen2);
    assert_eq!(
        snapshot2.run_command("stale_check", "").await.unwrap(),
        Some("entry-2".to_string())
    );
    // The replaced snapshot remains readable while its handles stay stale.
    assert_eq!(snapshot1.tools().len(), 1);
    assert_eq!(
        snapshot1
            .run_command("stale_check", "")
            .await
            .unwrap_err()
            .to_string(),
        stale_write.to_string()
    );
    let entries = store.entries("session-1").unwrap();
    assert_eq!(entries.len(), 2);
    assert!(matches!(
        &entries[0].kind,
        EntryKind::Custom { data, namespace }
            if namespace.as_deref() == Some("conf") && data["generation"] == json!(gen1.get())
    ));
    assert!(matches!(
        &entries[1].kind,
        EntryKind::Custom { data, namespace }
            if namespace.as_deref() == Some("conf") && data["generation"] == json!(gen2.get())
    ));
}

struct ScopeCommand;

#[async_trait]
impl CommandHandler for ScopeCommand {
    async fn execute(&self, _args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        Ok(describe_scope(ctx.scope()))
    }
}

struct ScopedEventHandler {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl EventHandler for ScopedEventHandler {
    async fn handle(
        &self,
        _event: &ExtensionEvent,
        _ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push("unscoped".to_string());
        Ok(())
    }

    async fn handle_scoped(
        &self,
        event: &ExtensionEvent,
        scope: &ExecutionScope,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "event:{}:explicit={}:ctx={}",
            event.kind(),
            describe_scope(Some(scope)),
            describe_scope(ctx.scope())
        ));
        Ok(())
    }
}

struct ScopedBusHandler {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl BusHandler for ScopedBusHandler {
    async fn handle(
        &self,
        topic: &str,
        payload: &Value,
        scope: Option<&ExecutionScope>,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "bus:{topic}:{}:explicit={}:ctx={}",
            payload,
            describe_scope(scope),
            describe_scope(ctx.scope())
        ));
        Ok(())
    }
}

struct SettledContinue {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SettledHandler for SettledContinue {
    async fn on_settled(
        &self,
        _event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("settled:ctx={}", describe_scope(ctx.scope())));
        Ok(Some(RuntimeInputRequest::new(
            "settled",
            InputDelivery::Queue,
            "settled-1",
            AgentInput::text("continue"),
        )))
    }
}

struct ScopeExtension {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Extension for ScopeExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_command(RegisteredCommand::new(
            "scope_cmd",
            "reports its execution scope",
            Arc::new(ScopeCommand),
        ))?;
        api.on(
            EventKind::TurnStart,
            Arc::new(ScopedEventHandler {
                log: Arc::clone(&self.log),
            }),
        )?;
        api.subscribe_bus(
            "conformance/child",
            Arc::new(ScopedBusHandler {
                log: Arc::clone(&self.log),
            }),
        )?;
        api.on_settled(Arc::new(SettledContinue {
            log: Arc::clone(&self.log),
        }))?;
        Ok(())
    }
}

#[tokio::test]
async fn child_execution_scope_flows_through_commands_events_bus_and_settled() {
    let host = loom_ext::ExtensionHost::default();
    let log = Arc::new(Mutex::new(Vec::new()));
    let base_scope = scope("base-session", "base-agent");
    let mut builder = host.begin_generation();
    builder.set_scope(Some(base_scope.clone()));
    builder
        .add_extension(
            "scoped",
            manifest("scoped"),
            ScopeExtension {
                log: Arc::clone(&log),
            },
        )
        .await
        .unwrap();
    let snapshot = builder.publish().unwrap();

    assert_eq!(
        snapshot
            .run_command("scope_cmd", "")
            .await
            .unwrap()
            .unwrap(),
        describe_scope(Some(&base_scope))
    );
    let override_scope = scope("override-session", "override-agent");
    assert_eq!(
        snapshot
            .run_command_scoped("scope_cmd", "", &override_scope)
            .await
            .unwrap()
            .unwrap(),
        describe_scope(Some(&override_scope))
    );

    let mut event_scope = child_scope();
    event_scope.session_id = "event-session".to_string();
    event_scope.agent_id = "event-agent".to_string();
    snapshot
        .dispatch_event_with_scope(&ExtensionEvent::TurnStart { turn: 1 }, &event_scope)
        .await
        .unwrap();

    let bus_scope = child_scope();
    publish_bus_event(
        &snapshot,
        "conformance/child",
        &json!({ "event": "child" }),
        Some(&bus_scope),
    )
    .await
    .unwrap();

    let settled_scope = child_scope();
    let requests = loom_ext::collect_settled_requests(
        &snapshot,
        &ExtensionEvent::AgentSettled {
            scope: settled_scope.clone(),
            branch: None,
            reason: None,
            error: None,
        },
    )
    .await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].context.scope(), Some(&base_scope));
    assert_eq!(requests[0].request.trigger, "settled");
    assert_eq!(requests[0].request.delivery, InputDelivery::Queue);
    assert_eq!(requests[0].request.idempotency_key, "settled-1");
    assert_eq!(
        describe_scope(requests[0].context.scope()),
        describe_scope(Some(&base_scope))
    );

    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(
        log[0].contains(&format!("explicit={}", describe_scope(Some(&event_scope)))),
        "{log:?}"
    );
    assert!(
        log[0].contains(&format!("ctx={}", describe_scope(Some(&base_scope)))),
        "{log:?}"
    );
    assert!(
        log[1].starts_with("bus:conformance/child:{\"event\":\"child\"}"),
        "{log:?}"
    );
    assert!(
        log[1].contains(&format!("explicit={}", describe_scope(Some(&bus_scope)))),
        "{log:?}"
    );
    assert!(
        log[2] == format!("settled:ctx={}", describe_scope(Some(&base_scope))),
        "{log:?}"
    );
}

fn sample_descriptor() -> UiDescriptor {
    UiDescriptor {
        extension: "fixture".to_string(),
        id: "goal-progress".to_string(),
        slot: UiSlot::Status,
        text: "step 1 of 3".to_string(),
        title: Some("Goal".to_string()),
        detail: Some("running".to_string()),
        level: Some(UiDescriptorLevel::Success),
        progress: Some(UiDescriptorProgress {
            current: 1,
            total: Some(3),
        }),
        custom_type: Some("goal_progress".to_string()),
        ephemeral: false,
    }
}

fn sample_render_descriptor() -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: "fixture".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "goal_card".to_string(),
        fallback_text: "goal: running".to_string(),
        title: Some("Goal".to_string()),
        label: None,
        accent: Some("green".to_string()),
        structured_content: Some(json!({ "step": 1 })),
    }
}

fn sample_resource() -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: "ui://fixture/goal".to_string(),
        extension: "fixture".to_string(),
        title: Some("Goal".to_string()),
        fallback_text: "goal: running".to_string(),
        structured_content: Some(json!({ "step": 1 })),
        csp: UiCspPolicy::default(),
        permissions: vec![UiResourcePermission::ReadSession],
    }
}

#[test]
fn protocol_capability_negotiation_and_type_roundtrips() {
    let params = InitializeParams {
        client_info: ClientInfo {
            name: "conformance-client".to_string(),
            version: "0.1.0".to_string(),
        },
        protocol_version: PROTOCOL_VERSION,
        capabilities: Some(json!({
            "extension_ui": {
                "slots": ["status", "render"],
                "rich_ui": true,
                "ui_resources": true
            }
        })),
    };
    assert_eq!(params.protocol_version, 1);
    let params_value = serde_json::to_value(&params).unwrap();
    let params_roundtrip: InitializeParams = serde_json::from_value(params_value).unwrap();
    assert_eq!(params_roundtrip, params);

    let result = InitializeResult {
        server_info: ServerInfo {
            name: "loom-app-server".to_string(),
            version: "0.1.0".to_string(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: 1,
        capabilities: ServerCapabilities {
            attachments: true,
            streaming: StreamingCapabilities {
                text: true,
                thinking: true,
                tool_input: true,
                tool_output: true,
            },
            media: vec![loom_core::MediaKind::Image],
            steering: vec!["steer".to_string(), "queue".to_string()],
            compaction_events: true,
            retry_events: true,
            approval_recorder: false,
            methods: methods::ALL
                .iter()
                .map(|method| method.to_string())
                .collect(),
            durable_journal: true,
            ui_descriptors: vec!["status".to_string(), "render".to_string()],
            ui_rich_documents: true,
            ui_resources: true,
            permission_modes: Vec::new(),
        },
        workspace: Some(WorkspaceInfo {
            root: "/workspace".to_string(),
            name: Some("workspace".to_string()),
        }),
    };
    let result_value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        result_value["capabilities"]["methods"]
            .as_array()
            .unwrap()
            .len(),
        methods::ALL.len()
    );
    let result_roundtrip: InitializeResult = serde_json::from_value(result_value).unwrap();
    assert_eq!(result_roundtrip, result);

    let parsed = parse_client_ui_capabilities(params.capabilities.as_ref()).unwrap();
    assert!(parsed.supports_slot(UiSlot::Status));
    assert!(parsed.supports_render());
    assert!(!parsed.supports_slot(UiSlot::Widget));
    assert!(parsed.supports_resources());
    assert!(parsed.is_enabled());
    assert_eq!(parsed.slots.len(), 2);

    let legacy = parse_client_ui_capabilities(Some(&json!({ "extension_ui": true }))).unwrap();
    assert_eq!(legacy, ClientUiCapabilities::all());
    assert!(legacy.supports_slot(UiSlot::Toast));
    assert!(legacy.supports_render());
    assert!(!legacy.supports_resources());

    let none = parse_client_ui_capabilities(None).unwrap();
    assert_eq!(none, ClientUiCapabilities::none());
    assert!(
        parse_client_ui_capabilities(Some(&json!({ "unrelated": true })))
            .unwrap()
            .slots
            .is_empty()
    );
    assert!(
        parse_client_ui_capabilities(Some(&json!({ "extension_ui": { "slots": "status" } })))
            .is_err()
    );
    assert!(
        parse_client_ui_capabilities(Some(&json!({ "extension_ui": { "slots": ["nope"] } })))
            .is_err()
    );

    let descriptor = sample_descriptor();
    validate_ui_descriptor(&descriptor).unwrap();
    let render = sample_render_descriptor();
    validate_ui_render_descriptor(&render).unwrap();
    let resource = sample_resource();
    validate_ui_resource_declaration(&resource).unwrap();

    let snapshot = Snapshot {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq: 2,
        status: SessionStatus::Running,
        active_turn: Some(ActiveTurn {
            turn_id: "turn-1".to_string(),
            index: 1,
        }),
        info: {
            let mut info = SessionInfo::default();
            info.name = Some("demo".to_string());
            info.model = Some("scripted".to_string());
            info.permission_mode = Some("ask".to_string());
            info.thinking_level = Some("medium".to_string());
            info.plan = Some(SessionPlanState {
                active: true,
                contents: Some("plan".to_string()),
            });
            info.context = Some(ContextUsage {
                prompt_tokens: 10,
                context_window: 1000,
            });
            info
        },
        messages: vec![SnapshotMessage {
            entry_id: Some("entry-1".to_string()),
            message: Message::user("hello"),
        }],
        history_cursor: Some("entry-1".to_string()),
        pending_interactions: Vec::new(),
        usage: Some(SessionUsageSummary {
            input_tokens: 1,
            output_tokens: 2,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cost_usd: Some(0.01),
        }),
        extension_states: vec![ExtensionStateSnapshot {
            extension: "fixture".to_string(),
            key: "goal".to_string(),
            revision: 1,
            value: json!({ "step": 1 }),
            status: Some(WireStatus {
                text: "running".to_string(),
                level: WireLevel::Warning,
            }),
        }],
        ui_descriptors: vec![descriptor],
        ui_render_descriptors: vec![render],
        ui_resources: vec![resource],
    };
    let snapshot_value = serde_json::to_value(&snapshot).unwrap();
    for field in [
        "extension_states",
        "ui_descriptors",
        "ui_render_descriptors",
        "ui_resources",
        "history_cursor",
    ] {
        assert!(snapshot_value.get(field).is_some(), "missing {field}");
    }
    let snapshot_roundtrip: Snapshot = serde_json::from_value(snapshot_value).unwrap();
    assert_eq!(snapshot_roundtrip, snapshot);

    let event_params = SessionEventParams {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq: 3,
        event_id: "evt-3".to_string(),
        timestamp: 1_700_000_000_000,
        event: SessionEvent::MessageDelta {
            message_id: "msg-1".to_string(),
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "hi".to_string(),
            },
        },
    };
    let event_value = serde_json::to_value(&event_params).unwrap();
    assert_eq!(event_value["event"]["type"], "message_delta");
    assert_eq!(event_value["event"]["delta"]["type"], "text_delta");
    let event_roundtrip: SessionEventParams = serde_json::from_value(event_value).unwrap();
    assert_eq!(event_roundtrip, event_params);

    let ui_event = SessionEventParams {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq: 4,
        event_id: "evt-4".to_string(),
        timestamp: 1_700_000_000_001,
        event: SessionEvent::UiDescriptors {
            descriptors: vec![sample_descriptor()],
            render_descriptors: vec![sample_render_descriptor()],
        },
    };
    let ui_value = serde_json::to_value(&ui_event).unwrap();
    assert_eq!(ui_value["event"]["type"], "ui_descriptors");
    let ui_roundtrip: SessionEventParams = serde_json::from_value(ui_value).unwrap();
    assert_eq!(ui_roundtrip, ui_event);
}

struct AskCommand;

#[async_trait]
impl CommandHandler for AskCommand {
    async fn execute(&self, _args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        let document = UiDocument {
            title: Some("Confirm".to_string()),
            body: vec![UiNode::Confirm {
                id: "ok".to_string(),
                label: "Proceed?".to_string(),
                default: Some(false),
            }],
        };
        let response = ctx.request_ui(document).await?;
        Ok(format!(
            "{:?}|{}",
            response.action,
            response.values.get("ok").cloned().unwrap_or(Value::Null)
        ))
    }
}

struct RememberCommand;

#[async_trait]
impl CommandHandler for RememberCommand {
    async fn execute(&self, _args: &str, ctx: &CommandContext) -> Result<String, LoomError> {
        let custom_id = ctx.append_entry("notes", json!({ "text": "memo" }))?;
        let state_id = ctx.append_state(
            "goal",
            json!({ "step": 1 }),
            Some(ExtensionStateStatus {
                text: "running".to_string(),
                level: ExtensionStateLevel::Warning,
            }),
        )?;
        let entries = ctx.read_entries(None, None)?;
        let messages = ctx.session_messages()?;
        Ok(format!(
            "{custom_id}|{state_id}|{}|{}",
            entries.len(),
            messages.len()
        ))
    }
}

struct FixtureExtension {
    provider: Arc<ScriptedProvider>,
}

#[async_trait]
impl Extension for FixtureExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        api.register_command(RegisteredCommand::new(
            "ask",
            "requests custom UI",
            Arc::new(AskCommand),
        ))?;
        api.register_command(RegisteredCommand::new(
            "remember",
            "stores extension entries",
            Arc::new(RememberCommand),
        ))?;
        let provider: Arc<dyn ModelProvider> = self.provider.clone();
        api.register_provider(provider)?;
        Ok(())
    }
}

#[tokio::test]
async fn fixtures_integrate_with_extension_host_session_store_ui_and_provider() {
    let store = MemorySessionStore::new();
    let session = store.create().unwrap();
    store
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("history"),
            },
        )
        .unwrap();
    let sink = SessionEntrySink::new(store.clone(), &session.id);
    let broker = MockUiBroker::new();
    let mut values = BTreeMap::new();
    values.insert("ok".to_string(), json!(true));
    broker.push_response(ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values,
    });
    let provider = Arc::new(ScriptedProvider::named(
        "scripted",
        vec![vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "hello ".to_string(),
            },
            ModelEvent::Message(Message::assistant_text("hello world")),
        ]],
    ));
    let host = loom_ext::ExtensionHost::default()
        .with_entry_sink(Arc::new(sink))
        .with_ui_broker(Arc::new(broker.clone()));
    let mut builder = host.begin_generation();
    builder
        .add_extension(
            "fixture",
            manifest("fixture"),
            FixtureExtension {
                provider: Arc::clone(&provider),
            },
        )
        .await
        .unwrap();
    let snapshot = builder.publish().unwrap();

    let ask = snapshot.run_command("ask", "").await.unwrap().unwrap();
    assert_eq!(ask, "Submitted|true");
    let calls = broker.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(matches!(calls[0], MockUiCall::Show(_)));
    assert!(matches!(calls[1], MockUiCall::Wait(_)));
    let handles = broker.handles();
    assert_eq!(handles.len(), 1);
    assert_eq!(handles[0].request_id, "ui-1");
    assert_eq!(handles[0].extension, "fixture");
    let document = broker.document(&handles[0]).unwrap();
    assert_eq!(document.title.as_deref(), Some("Confirm"));
    assert_eq!(document.body.len(), 1);

    let remember = snapshot.run_command("remember", "").await.unwrap().unwrap();
    assert_eq!(remember, "entry-2|entry-3|2|1");
    let entries = store.entries("session-1").unwrap();
    assert_eq!(entries.len(), 3);
    match &entries[1].kind {
        EntryKind::Custom { data, namespace } => {
            assert_eq!(namespace.as_deref(), Some("notes"));
            assert_eq!(data, &json!({ "text": "memo" }));
        }
        other => panic!("expected custom entry, got {other:?}"),
    }
    match &entries[2].kind {
        EntryKind::ExtensionState {
            extension,
            key,
            value,
            status,
        } => {
            assert_eq!(extension, "fixture");
            assert_eq!(key, "goal");
            assert_eq!(value, &json!({ "step": 1 }));
            let status = status.as_ref().unwrap();
            assert_eq!(status.text, "running");
            assert_eq!(status.level, SessionStateLevel::Warning);
        }
        other => panic!("expected extension state, got {other:?}"),
    }

    let providers = snapshot.providers();
    let (name, registered) = providers
        .iter()
        .find(|(name, _)| name == "scripted")
        .expect("registered provider");
    assert_eq!(name, "scripted");
    let request = ModelRequest {
        model: "scripted-model".to_string(),
        system: None,
        messages: vec![Message::user("ping")],
        tools: Vec::new(),
        params: Default::default(),
        cancel: CancellationToken::new(),
    };
    let events: Vec<ModelEvent> = registered.stream(request).collect::<Vec<_>>().await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(matches!(
        &events[0],
        ModelEvent::TextDelta { index: 0, delta } if delta == "hello "
    ));
    assert!(matches!(
        &events[1],
        ModelEvent::Message(message)
            if message.role == Role::Assistant && message == &Message::assistant_text("hello world")
    ));
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "scripted-model");
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(provider.remaining_responses(), 0);
}
