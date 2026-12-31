//! Conformance checks for protocol capability negotiation and in-memory
//! fixture integration over `loom-ext::abi` contracts.

use std::collections::BTreeMap;

use futures::StreamExt;
use loom_core::{CancellationToken, Message, ModelEvent, ModelProvider, ModelRequest, Role};
use loom_ext::abi::{AbiExecutionScope, UiBrokerBackend};
use loom_protocol::{
    ActiveTurn, ClientInfo, ClientUiCapabilities, ContextUsage, ExtensionStateLevel as WireLevel,
    ExtensionStateSnapshot, ExtensionStateStatus as WireStatus, InitializeParams, InitializeResult,
    MessageDelta, PROTOCOL_VERSION, ServerCapabilities, ServerInfo, SessionEvent,
    SessionEventParams, SessionInfo, SessionStatus, SessionUsageSummary, Snapshot, SnapshotMessage,
    StreamingCapabilities, UiCspPolicy, UiDescriptor, UiDescriptorLevel, UiDescriptorProgress,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiResourcePermission, UiSlot,
    WorkspaceInfo, methods, parse_client_ui_capabilities, validate_ui_descriptor,
    validate_ui_render_descriptor, validate_ui_resource_declaration,
};
use loom_session::entry::{
    EntryKind, ExtensionStateLevel as SessionStateLevel, ExtensionStateStatus as SessionStateStatus,
};
use loom_session::store::SessionStore;
use loom_testing::{MemorySessionStore, MockUiBroker, MockUiCall, ScriptedProvider};
use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiRequest, ExtensionUiResponse, UiDocument, UiNode,
};
use serde_json::json;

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
        ttl_ms: None,
        lines: Vec::new(),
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
        slots: None,
        group_key: None,
        group_label: None,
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
            input_queue: false,
            tasks: false,
            methods: methods::ALL
                .iter()
                .map(|method| method.to_string())
                .collect(),
            durable_journal: true,
            ui_descriptors: vec!["status".to_string(), "render".to_string()],
            ui_rich_documents: true,
            ui_resources: true,
            permission_modes: Vec::new(),
            permission_mode_descriptors: Vec::new(),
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
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Running,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: Some(ActiveTurn {
            turn_id: "turn-1".to_string(),
            index: 1,
        }),
        active_work: None,
        info: {
            let mut info = SessionInfo::default();
            info.name = Some("demo".to_string());
            info.model = Some("scripted".to_string());
            info.permission_mode = Some("ask".to_string());
            info.thinking_level = Some("medium".to_string());
            info.context = Some(ContextUsage {
                prompt_tokens: 10,
                context_window: 1000,
                ..Default::default()
            });
            info
        },
        messages: vec![SnapshotMessage {
            entry_id: Some("entry-1".to_string()),
            message: Message::user("hello"),
        }],
        history_cursor: Some("entry-1".to_string()),
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: Some(SessionUsageSummary {
            input_tokens: 1,
            output_tokens: 2,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            reasoning_tokens: None,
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
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        tasks: Vec::new(),
        diagnostics: Vec::new(),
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
        execution: None,
        frame: None,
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
        execution: None,
        frame: None,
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

#[tokio::test]
async fn fixtures_integrate_session_store_ui_backend_and_provider() {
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
    store
        .append(
            &session.id,
            EntryKind::Custom {
                data: json!({ "text": "memo" }),
                namespace: Some("notes".to_string()),
            },
        )
        .unwrap();
    store
        .append(
            &session.id,
            EntryKind::ExtensionState {
                extension: "fixture".to_string(),
                key: "goal".to_string(),
                value: json!({ "step": 1 }),
                status: Some(SessionStateStatus {
                    text: "running".to_string(),
                    level: SessionStateLevel::Warning,
                }),
            },
        )
        .unwrap();

    let scope = AbiExecutionScope::root(&session.id);
    let broker = MockUiBroker::new();
    let mut values = BTreeMap::new();
    values.insert("ok".to_string(), json!(true));
    broker.push_response(ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values,
        action_id: None,
    });
    let handle = broker
        .show(
            &scope,
            "fixture",
            ExtensionUiRequest {
                extension: "fixture".to_string(),
                generation: 1,
                document: UiDocument {
                    title: Some("Confirm".to_string()),
                    body: vec![UiNode::Confirm {
                        id: "ok".to_string(),
                        label: "Proceed?".to_string(),
                        default: Some(false),
                    }],
                    actions: Vec::new(),
                },
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let response = broker
        .wait(&scope, "fixture", &handle, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    assert_eq!(response.values.get("ok"), Some(&json!(true)));

    let calls = broker.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(matches!(calls[0], MockUiCall::Show(_)));
    assert!(matches!(calls[1], MockUiCall::Wait(_)));
    assert_eq!(broker.handles(), vec![handle.clone()]);
    assert_eq!(handle.request_id, "ui-1");
    assert_eq!(handle.extension, "fixture");
    let document = broker.document(&handle).unwrap();
    assert_eq!(document.title.as_deref(), Some("Confirm"));
    assert_eq!(document.body.len(), 1);

    let entries = store.entries(&session.id).unwrap();
    assert_eq!(entries.len(), 3);
    assert!(matches!(
        &entries[1].kind,
        EntryKind::Custom { data, namespace }
            if namespace.as_deref() == Some("notes") && data == &json!({ "text": "memo" })
    ));
    assert!(matches!(
        &entries[2].kind,
        EntryKind::ExtensionState {
            extension,
            key,
            value,
            status: Some(status),
        } if extension == "fixture"
            && key == "goal"
            && value == &json!({ "step": 1 })
            && status.text == "running"
            && status.level == SessionStateLevel::Warning
    ));

    let provider = ScriptedProvider::named(
        "scripted",
        vec![vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: "hello ".to_string(),
            },
            ModelEvent::Message(Message::assistant_text("hello world")),
        ]],
    );
    let request = ModelRequest {
        model: "scripted-model".to_string(),
        system: None,
        messages: vec![Message::user("ping")],
        tools: Vec::new(),
        params: Default::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<ModelEvent> = provider.stream(request).collect::<Vec<_>>().await;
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
