use loom_core::{ErrorKind, LoomError, Message};
use loom_protocol::{
    ActiveTurn, ClientInfo, ContextUsage, EXTENSION_API_VERSION, ExtensionStateLevel,
    ExtensionStateSnapshot, ExtensionStateStatus, InitializeParams, InitializeResult, MessageDelta,
    PROTOCOL_VERSION, Request, SNAPSHOT_MESSAGE_LIMIT, ServerCapabilities, ServerInfo,
    SessionEvent, SessionEventParams, SessionInfo, SessionStatus, SessionUsageSummary, Snapshot,
    SnapshotMessage, StreamingCapabilities, UiCspPolicy, UiDescriptor, UiDescriptorLevel,
    UiDescriptorProgress, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration,
    UiResourcePermission, UiSlot, WorkspaceInfo, methods, protocol_schema, protocol_schema_json,
};
use serde_json::{Value, json};

fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let name = reference
            .strip_prefix("#/definitions/")
            .unwrap_or_else(|| panic!("unsupported ref {reference}"));
        return &root["definitions"][name];
    }
    schema
}

fn matches(root: &Value, schema: &Value, value: &Value) -> bool {
    let schema = resolve(root, schema);
    let Some(object) = schema.as_object() else {
        return false;
    };
    if object.is_empty() {
        return true;
    }
    if let Some(expected) = object.get("const")
        && value != expected
    {
        return false;
    }
    if let Some(choices) = object.get("enum").and_then(Value::as_array)
        && !choices.iter().any(|choice| choice == value)
    {
        return false;
    }
    if let Some(branches) = object.get("oneOf").and_then(Value::as_array) {
        let count = branches
            .iter()
            .filter(|branch| matches(root, branch, value))
            .count();
        if count != 1 {
            return false;
        }
    }
    match object.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(map) = value.as_object() else {
                return false;
            };
            if let Some(required) = object.get("required").and_then(Value::as_array) {
                for key in required {
                    let key = key.as_str().unwrap();
                    if !map.contains_key(key) {
                        return false;
                    }
                }
            }
            if let Some(properties) = object.get("properties").and_then(Value::as_object) {
                for (key, property) in properties {
                    if let Some(item) = map.get(key)
                        && !matches(root, property, item)
                    {
                        return false;
                    }
                }
            }
            if let Some(minimum) = object.get("minimum").and_then(Value::as_i64)
                && let Some(number) = value.as_i64()
                && number < minimum
            {
                return false;
            }
            true
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                return false;
            };
            match object.get("items") {
                Some(item_schema) => items.iter().all(|item| matches(root, item_schema, item)),
                None => true,
            }
        }
        Some("string") => value.is_string(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        Some(other) => panic!("unsupported schema type {other}"),
        None => true,
    }
}

fn validate_definition(schema: &Value, name: &str, value: &Value) {
    assert!(
        matches(schema, &schema["definitions"][name], value),
        "serialized value does not match definition {name}: {value}"
    );
}

fn event_params(event: SessionEvent) -> Value {
    let params = SessionEventParams {
        session_id: "session-1".to_string(),
        log_epoch: 1,
        seq: 3,
        event_id: "event-3".to_string(),
        timestamp: 1_700_000_000_000,
        execution: Some(loom_protocol::ExecutionRef::new(
            "session-1",
            "agent",
            "inv-1",
        )),
        frame: Some(loom_protocol::ExecutionFrame::Invocation),
        event,
    };
    serde_json::to_value(params).unwrap()
}

fn sample_descriptor() -> UiDescriptor {
    UiDescriptor {
        extension: "ext".to_string(),
        id: "status".to_string(),
        slot: UiSlot::Status,
        text: "all good".to_string(),
        title: Some("Title".to_string()),
        detail: Some("Detail".to_string()),
        level: Some(UiDescriptorLevel::Info),
        progress: Some(UiDescriptorProgress {
            current: 1,
            total: Some(2),
        }),
        custom_type: Some("custom".to_string()),
        ephemeral: true,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

fn sample_render_descriptor() -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Entry,
        custom_type: "entry_card".to_string(),
        fallback_text: "fallback".to_string(),
        title: Some("Card".to_string()),
        label: Some("Label".to_string()),
        accent: Some("blue".to_string()),
        structured_content: Some(json!({ "a": 1 })),
        slots: None,
        group_key: None,
        group_label: None,
    }
}

fn sample_resource() -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: "ui://ext/dashboard".to_string(),
        extension: "ext".to_string(),
        title: Some("Dashboard".to_string()),
        fallback_text: "dashboard fallback".to_string(),
        structured_content: Some(json!({ "x": 1 })),
        csp: UiCspPolicy {
            script_src: vec!["https://cdn.example.com".to_string()],
            ..Default::default()
        },
        permissions: vec![UiResourcePermission::ReadSession],
    }
}

#[test]
fn schema_document_metadata_and_methods_are_complete() {
    let schema = protocol_schema();
    assert_eq!(schema, protocol_schema());
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert!(
        schema["$id"]
            .as_str()
            .is_some_and(|id| id.starts_with("https://"))
    );
    assert!(!schema["title"].as_str().unwrap_or_default().is_empty());
    assert!(schema["definitions"].as_object().unwrap().len() > 20);
    assert_eq!(schema["protocol_version"], json!(PROTOCOL_VERSION));
    assert_eq!(schema["protocol_version"], json!(1));
    assert_eq!(
        schema["extension_api_version"],
        json!(EXTENSION_API_VERSION)
    );
    assert_eq!(
        schema["snapshot_message_limit"],
        json!(SNAPSHOT_MESSAGE_LIMIT)
    );

    let listed: Vec<&str> = schema["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|method| method.as_str().unwrap())
        .collect();
    assert_eq!(listed, methods::ALL);
    for method in methods::ALL {
        assert!(listed.contains(method), "missing method {method}");
    }
    let request_enum: Vec<&str> = schema["definitions"]["RequestMethod"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|method| method.as_str().unwrap())
        .collect();
    assert_eq!(request_enum, methods::ALL);
    let notifications: Vec<&str> = schema["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|method| method.as_str().unwrap())
        .collect();
    assert_eq!(
        notifications,
        vec![
            methods::SESSION_EVENT,
            methods::EXTENSION_UI_SHOW,
            methods::EXTENSION_UI_UPDATE,
            methods::EXTENSION_UI_CLOSE,
            methods::EXTENSION_UI_RESOURCE_MESSAGE,
        ]
    );
    let notification_enum: Vec<&str> = schema["definitions"]["NotificationMethod"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|method| method.as_str().unwrap())
        .collect();
    assert_eq!(notification_enum, notifications);
}

#[test]
fn schema_matches_committed_document() {
    let schema = protocol_schema();
    let expected = format!("{}\n", serde_json::to_string_pretty(&schema).unwrap());
    assert_eq!(protocol_schema_json(), expected);
    assert_eq!(
        include_str!("../../../../docs/protocol/schema.json"),
        protocol_schema_json()
    );
    let committed: Value =
        serde_json::from_str(include_str!("../../../../docs/protocol/schema.json")).unwrap();
    assert_eq!(committed, schema);
}

#[test]
fn initialize_and_envelope_samples_match_definitions() {
    let schema = protocol_schema();
    let all_slots: Vec<&str> = loom_protocol::UiCapabilitySlot::ALL
        .iter()
        .map(|slot| slot.as_str())
        .collect();
    let params = InitializeParams {
        client_info: ClientInfo {
            name: "schema-client".to_string(),
            version: "1.0".to_string(),
        },
        protocol_version: PROTOCOL_VERSION,
        capabilities: Some(json!({
            "extension_ui": {
                "slots": all_slots,
                "modals": true,
                "rich_ui": true,
                "ui_resources": true
            }
        })),
    };
    validate_definition(
        &schema,
        "InitializeParams",
        &serde_json::to_value(&params).unwrap(),
    );

    let result = InitializeResult {
        server_info: ServerInfo {
            name: "loom-app-server".to_string(),
            version: "0.1.0".to_string(),
        },
        protocol_version: PROTOCOL_VERSION,
        api_version: EXTENSION_API_VERSION,
        capabilities: ServerCapabilities {
            attachments: true,
            streaming: StreamingCapabilities {
                text: true,
                thinking: true,
                tool_input: true,
                tool_output: true,
            },
            media: vec![loom_core::MediaKind::Image, loom_core::MediaKind::File],
            steering: vec!["steer".to_string(), "follow_up".to_string()],
            compaction_events: true,
            retry_events: true,
            methods: methods::ALL
                .iter()
                .map(|method| method.to_string())
                .collect(),
            durable_journal: true,
            ui_descriptors: loom_protocol::UiCapabilitySlot::ALL
                .iter()
                .map(|slot| slot.as_str().to_string())
                .collect(),
            ui_rich_documents: true,
            ui_resources: true,
            permission_modes: Vec::new(),
            permission_mode_descriptors: Vec::new(),
            approval_recorder: true,
            input_queue: true,
            tasks: true,
        },
        workspace: Some(WorkspaceInfo {
            root: "/workspace".to_string(),
            name: Some("workspace".to_string()),
        }),
    };
    validate_definition(
        &schema,
        "InitializeResult",
        &serde_json::to_value(&result).unwrap(),
    );

    let request = Request::new(1, methods::SESSION_PROMPT).with_params(json!({
        "session_id": "session-1",
        "content": [{ "type": "text", "text": "hi" }],
        "streaming_behavior": "follow_up"
    }));
    validate_definition(
        &schema,
        "JsonRpcRequest",
        &serde_json::to_value(&request).unwrap(),
    );

    let error = LoomError::new(ErrorKind::Session, "session not found")
        .with_details(json!({ "session_id": "missing" }));
    validate_definition(&schema, "LoomError", &serde_json::to_value(&error).unwrap());
    let rpc_error = loom_protocol::RpcError::with_error_info(-32002, error);
    validate_definition(
        &schema,
        "RpcError",
        &serde_json::to_value(&rpc_error).unwrap(),
    );
}

#[test]
fn session_info_requires_no_fields_and_allows_metadata() {
    let schema = protocol_schema();
    let definition = &schema["definitions"]["SessionInfo"];
    assert!(definition.get("required").is_none());
    let minimal = serde_json::to_value(SessionInfo::default()).unwrap();
    assert_eq!(minimal, json!({}));
    validate_definition(&schema, "SessionInfo", &minimal);
    let with_metadata = json!({
        "metadata": { "app": "assistant", "step": 2 }
    });
    validate_definition(&schema, "SessionInfo", &with_metadata);
    let decoded: SessionInfo = serde_json::from_value(with_metadata).unwrap();
    assert_eq!(decoded.metadata["app"], "assistant");
}

#[test]
fn snapshot_sample_matches_definition() {
    let schema = protocol_schema();
    let mut info = SessionInfo::default();
    info.name = Some("Demo".to_string());
    info.model = Some("model-a".to_string());
    info.permission_mode = Some("ask".to_string());
    info.thinking_level = Some("high".to_string());
    info.context = Some(ContextUsage {
        prompt_tokens: 10,
        context_window: 100,
        ..Default::default()
    });
    info.metadata.insert("app".to_string(), json!("demo"));
    let snapshot = Snapshot {
        session_id: "session-1".to_string(),
        log_epoch: 2,
        seq: 9,
        commit_seq: loom_protocol::CommitSeq::new(4),
        writer_epoch: 1,
        branch_id: Some("main".to_string()),
        head: Some("entry-1".to_string()),
        status: SessionStatus::Running,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: Some(ActiveTurn {
            turn_id: "turn-1".to_string(),
            index: 1,
        }),
        active_work: Some(loom_protocol::ActiveBackgroundWork {
            background_tasks: 0,
            subagents: 0,
        }),
        tasks: Vec::new(),
        info,
        messages: vec![SnapshotMessage {
            entry_id: Some("entry-1".to_string()),
            message: Message::user("hi"),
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
            reasoning_tokens: Some(1),
            cost_usd: Some(0.1),
        }),
        extension_states: vec![ExtensionStateSnapshot {
            extension: "ext".to_string(),
            key: "goal".to_string(),
            revision: 1,
            value: json!({ "step": 2 }),
            status: Some(ExtensionStateStatus {
                text: "running".to_string(),
                level: ExtensionStateLevel::Warning,
            }),
        }],
        ui_descriptors: vec![sample_descriptor()],
        ui_render_descriptors: vec![sample_render_descriptor()],
        ui_resources: vec![sample_resource()],
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    };
    let value = serde_json::to_value(&snapshot).unwrap();
    validate_definition(&schema, "Snapshot", &value);
    for field in [
        "extension_states",
        "ui_descriptors",
        "ui_render_descriptors",
        "ui_resources",
        "history_cursor",
    ] {
        assert!(value.get(field).is_some(), "sample missing {field}");
    }
    validate_definition(&schema, "SessionLoadResult", &json!({ "snapshot": value }));
    validate_definition(
        &schema,
        "SessionSubscribeResult",
        &json!({ "snapshot": value, "replayed": true }),
    );
}

#[test]
fn session_event_variants_and_samples_match_definitions() {
    let schema = protocol_schema();
    let expected_variants: Vec<(&str, Vec<&str>)> = vec![
        ("agent_start", vec![]),
        ("agent_end", vec!["reason"]),
        ("state_changed", vec!["info"]),
        ("turn_start", vec!["turn_id", "index"]),
        ("turn_end", vec!["turn_id", "index"]),
        ("message_start", vec!["message_id", "role", "turn_id"]),
        ("message_delta", vec!["message_id", "delta"]),
        ("message_end", vec!["message_id", "message"]),
        ("tool_start", vec!["tool_call_id", "tool_name", "arguments"]),
        ("tool_update", vec!["tool_call_id", "tool_name", "update"]),
        (
            "tool_end",
            vec!["tool_call_id", "tool_name", "result", "is_error"],
        ),
        ("interaction_pending", vec!["interaction"]),
        ("interaction_resolved", vec!["interaction_id", "resolution"]),
        ("retry_start", vec!["attempt", "delay_ms", "reason"]),
        ("retry_end", vec!["attempt", "outcome"]),
        ("compaction_start", vec!["trigger"]),
        ("compaction_end", vec!["trigger", "outcome"]),
        ("error", vec!["error"]),
        (
            "extension_state",
            vec!["extension", "key", "revision", "value"],
        ),
        ("ui_descriptors", vec![]),
        ("ui_resources", vec![]),
        ("subsession_updated", vec!["descriptor"]),
        ("task_updated", vec!["task"]),
        ("active_work_updated", vec!["active_work"]),
        ("board_posted", vec!["board_id", "post"]),
        ("commands_changed", vec![]),
        ("themes_changed", vec![]),
        (
            "ui_prompt_state_changed",
            vec!["active_count", "depth", "waiting_for_input"],
        ),
        ("queued_inputs_updated", vec![]),
        ("diagnostic", vec!["diagnostic"]),
        ("custom", vec![]),
    ];
    let variants = schema["definitions"]["SessionEvent"]["oneOf"]
        .as_array()
        .unwrap();
    assert_eq!(variants.len(), expected_variants.len());
    for (variant, (name, required)) in variants.iter().zip(&expected_variants) {
        assert_eq!(variant["properties"]["type"]["const"], json!(name));
        let actual: Vec<&str> = variant["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert_eq!(actual[0], "type");
        assert_eq!(&actual[1..], required.as_slice(), "variant {name}");
    }

    let delta_variants: Vec<&str> = schema["definitions"]["MessageDelta"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|variant| variant["properties"]["type"]["const"].as_str().unwrap())
        .collect();
    assert_eq!(
        delta_variants,
        vec![
            "text_delta",
            "thinking_delta",
            "thinking_signature_delta",
            "tool_call_start",
            "tool_call_args_delta",
            "block_end"
        ]
    );
    let update_variants: Vec<&str> = schema["definitions"]["ToolUpdate"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|variant| variant["properties"]["kind"]["const"].as_str().unwrap())
        .collect();
    assert_eq!(
        update_variants,
        vec!["stdout_delta", "stderr_delta", "progress"]
    );

    let samples = vec![
        event_params(SessionEvent::AgentStart),
        event_params(SessionEvent::MessageDelta {
            message_id: "message-1".to_string(),
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "hi".to_string(),
            },
        }),
        event_params(SessionEvent::ExtensionState {
            extension: "ext".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({ "step": 3 }),
            status: Some(ExtensionStateStatus {
                text: "running".to_string(),
                level: ExtensionStateLevel::Success,
            }),
        }),
        event_params(SessionEvent::UiDescriptors {
            descriptors: vec![sample_descriptor()],
            render_descriptors: vec![sample_render_descriptor()],
        }),
        event_params(SessionEvent::UiResources {
            ui_resources: vec![sample_resource()],
        }),
        event_params(SessionEvent::CommandsChanged),
        event_params(SessionEvent::ThemesChanged {
            themes: vec![loom_protocol::results::ThemeDescriptor {
                name: "solar".to_string(),
                description: Some("Warm solar palette".to_string()),
                data: serde_json::json!({"base": "dark", "accent": "#ffaa00"}),
            }],
        }),
        event_params(SessionEvent::UiPromptStateChanged {
            active_count: 2,
            depth: 2,
            waiting_for_input: true,
        }),
        event_params(SessionEvent::QueuedInputsUpdated {
            items: vec![loom_protocol::QueuedInputItem {
                id: "q-1".to_string(),
                text: "follow up".to_string(),
                behavior: loom_protocol::StreamingBehavior::FollowUp,
                attachment_count: 1,
                attachments: vec![loom_protocol::AttachmentRef {
                    artifact_ref: loom_core::ArtifactRef {
                        id: "blob-1".to_string(),
                        location: "memory://blob-1".to_string(),
                        bytes: 8,
                        sha256: Some("a".repeat(64)),
                    },
                    name: "shot.png".to_string(),
                    media_type: "image/png".to_string(),
                    bytes: 8,
                    sha256: "a".repeat(64),
                    kind: loom_core::MediaKind::Image,
                }],
                created_at_ms: 1_700_000_000_000,
            }],
        }),
        event_params(SessionEvent::Diagnostic {
            diagnostic: loom_protocol::DiagnosticEntry {
                key: "mcp:docs".to_string(),
                source: "mcp".to_string(),
                level: loom_protocol::DiagnosticLevel::Error,
                summary: "docs: connection closed".to_string(),
                detail: Some("EOF on stdout".to_string()),
                remediation: Some("run /mcp to inspect or reconnect".to_string()),
            },
        }),
    ];
    for sample in &samples {
        validate_definition(&schema, "SessionEventParams", sample);
    }
    let descriptor_event = &samples[samples.len() - 7];
    assert_eq!(descriptor_event["event"]["type"], "ui_descriptors");
    assert_eq!(
        descriptor_event["event"]["descriptors"][0]["slot"],
        "status"
    );
    assert_eq!(
        descriptor_event["event"]["render_descriptors"][0]["kind"],
        "entry"
    );
    let resource_event = &samples[samples.len() - 6];
    assert_eq!(resource_event["event"]["type"], "ui_resources");
    assert_eq!(
        resource_event["event"]["ui_resources"][0]["uri"],
        "ui://ext/dashboard"
    );
    let commands_changed_event = &samples[samples.len() - 5];
    assert_eq!(commands_changed_event["event"]["type"], "commands_changed");
    let themes_changed_event = &samples[samples.len() - 4];
    assert_eq!(themes_changed_event["event"]["type"], "themes_changed");
    assert_eq!(themes_changed_event["event"]["themes"][0]["name"], "solar");
    let prompt_state_event = &samples[samples.len() - 3];
    assert_eq!(
        prompt_state_event["event"]["type"],
        "ui_prompt_state_changed"
    );
    assert_eq!(prompt_state_event["event"]["active_count"], 2);
    assert_eq!(prompt_state_event["event"]["depth"], 2);
    assert_eq!(prompt_state_event["event"]["waiting_for_input"], true);
    let queued_event = &samples[samples.len() - 2];
    assert_eq!(queued_event["event"]["type"], "queued_inputs_updated");
    assert_eq!(queued_event["event"]["items"][0]["id"], "q-1");
    let diagnostic_event = samples.last().unwrap();
    assert_eq!(diagnostic_event["event"]["type"], "diagnostic");
    assert_eq!(diagnostic_event["event"]["diagnostic"]["key"], "mcp:docs");
}

#[test]
fn command_descriptor_output_action_fields_match_schema() {
    use loom_protocol::results::{
        CommandAction, CommandActionKind, CommandInfo, CommandKind, CommandOutputAction,
        CommandRunResult,
    };
    let schema = protocol_schema();
    let command = CommandInfo {
        name: "skill:review".into(),
        description: "Review code".into(),
        kind: CommandKind::Skill,
        source: Some("skills/review".into()),
        argument_hint: Some("[path]".into()),
        output_action: CommandOutputAction::SubmitToModel,
        action: Some(CommandAction::with_options(
            CommandActionKind::PickThinking,
            ["low", "high"],
        )),
        hidden: true,
        overrides_local: true,
        aliases: vec!["review".into()],
        has_completions: false,
        keybinding_hint: None,
    };
    let value = serde_json::to_value(&command).unwrap();
    assert_eq!(value["output_action"], "submit_to_model");
    assert_eq!(value["hidden"], true);
    assert_eq!(value["overrides_local"], true);
    assert_eq!(value["aliases"], json!(["review"]));
    validate_definition(&schema, "CommandInfo", &value);
    validate_definition(
        &schema,
        "CommandRunResult",
        &serde_json::to_value(CommandRunResult {
            output: "expanded".into(),
            command: Some(command.clone()),
            output_action: CommandOutputAction::SubmitToModel,
        })
        .unwrap(),
    );
    validate_definition(
        &schema,
        "SessionEvent",
        &serde_json::to_value(loom_protocol::SessionEvent::CommandsChanged).unwrap(),
    );
    validate_definition(
        &schema,
        "CommandListResult",
        &serde_json::to_value(loom_protocol::CommandListResult {
            commands: vec![command],
            diagnostics: Vec::new(),
        })
        .unwrap(),
    );
    let diag = loom_protocol::ResourceDiagnosticInfo {
        code: "collision".into(),
        severity: loom_protocol::DiagnosticSeverity::Warning,
        kind: Some("skill".into()),
        name: Some("review".into()),
        path: "/project/.agents/skills/review/SKILL.md".into(),
        replaced_path: Some("/user/.agents/skills/review/SKILL.md".into()),
        message: "skill `review` overridden".into(),
    };
    validate_definition(
        &schema,
        "ResourceDiagnosticInfo",
        &serde_json::to_value(&diag).unwrap(),
    );
    validate_definition(
        &schema,
        "ExtensionReloadResult",
        &serde_json::to_value(loom_protocol::ExtensionReloadResult {
            reloaded: true,
            diagnostics: vec![diag.clone()],
        })
        .unwrap(),
    );
    validate_definition(
        &schema,
        "ResourceReloadParams",
        &serde_json::to_value(loom_protocol::ResourceReloadParams {
            session_id: "session-1".into(),
        })
        .unwrap(),
    );
    validate_definition(
        &schema,
        "ResourceReloadResult",
        &serde_json::to_value(loom_protocol::ResourceReloadResult {
            added: vec!["alpha".into()],
            updated: vec!["beta".into()],
            removed: vec!["gamma".into()],
            invalid: vec!["broken".into()],
            generation: 2,
            diagnostics: vec![diag],
            model_index_changed: true,
            commands_changed: true,
        })
        .unwrap(),
    );
    let minimal: CommandInfo = serde_json::from_value(json!({"name": "help"})).unwrap();
    assert_eq!(minimal.output_action, CommandOutputAction::Display);
    assert!(!minimal.hidden);
    assert!(!minimal.overrides_local);
    assert_eq!(minimal.kind, CommandKind::Extension);
    let minimal_value = serde_json::to_value(&minimal).unwrap();
    assert!(minimal_value.get("hidden").is_none());
    assert!(minimal_value.get("overrides_local").is_none());
    validate_definition(&schema, "CommandInfo", &minimal_value);
}

#[test]
fn error_and_failure_definitions_match_core_contracts() {
    use loom_core::{
        ContentBlock, ErrorDisposition, ErrorPhase, ErrorVisibility, FailureOrigin, FailureRecord,
        SideEffectState, ToolFailure, ToolResult,
    };
    let schema = protocol_schema();
    let expected_kinds = [
        ErrorKind::Auth,
        ErrorKind::Permission,
        ErrorKind::InvalidRequest,
        ErrorKind::NotFound,
        ErrorKind::RateLimit,
        ErrorKind::QuotaExhausted,
        ErrorKind::Upstream,
        ErrorKind::Network,
        ErrorKind::Timeout,
        ErrorKind::ContextOverflow,
        ErrorKind::UnsupportedMedia,
        ErrorKind::ToolError,
        ErrorKind::ToolTimeout,
        ErrorKind::ToolUnavailable,
        ErrorKind::CompactionThrashing,
        ErrorKind::PolicyUnavailable,
        ErrorKind::ContentFiltered,
        ErrorKind::ApprovalTimeout,
        ErrorKind::UserRejected,
        ErrorKind::SuspensionExpired,
        ErrorKind::BudgetExhausted,
        ErrorKind::Cancelled,
        ErrorKind::Conflict,
        ErrorKind::Config,
        ErrorKind::Session,
        ErrorKind::Internal,
    ];
    let schema_kinds = schema["definitions"]["LoomError"]["properties"]["kind"]["enum"]
        .as_array()
        .unwrap();
    let expected_kind_values: Vec<Value> = expected_kinds
        .iter()
        .map(|k| serde_json::to_value(k).unwrap())
        .collect();
    assert_eq!(schema_kinds, &expected_kind_values);

    let expected_phases = [
        ErrorPhase::Setup,
        ErrorPhase::Transport,
        ErrorPhase::Stream,
        ErrorPhase::Tool,
        ErrorPhase::Hook,
        ErrorPhase::Middleware,
        ErrorPhase::Compaction,
        ErrorPhase::Policy,
        ErrorPhase::Budget,
        ErrorPhase::Session,
        ErrorPhase::Protocol,
        ErrorPhase::Unknown,
    ];
    let schema_phases = schema["definitions"]["LoomError"]["properties"]["phase"]["enum"]
        .as_array()
        .unwrap();
    let expected_phase_values: Vec<Value> = expected_phases
        .iter()
        .map(|p| serde_json::to_value(p).unwrap())
        .collect();
    assert_eq!(schema_phases, &expected_phase_values);

    let enriched_err = LoomError::new(ErrorKind::ApprovalTimeout, "expired")
        .with_phase(ErrorPhase::Policy)
        .with_request_id("req-42")
        .with_attempts(2);
    validate_definition(
        &schema,
        "LoomError",
        &serde_json::to_value(&enriched_err).unwrap(),
    );

    let failure = ToolFailure::new(
        FailureOrigin::Policy,
        ErrorKind::PolicyUnavailable,
        false,
        SideEffectState::NotStarted,
    )
    .with_phase(ErrorPhase::Policy)
    .with_code("policy_down")
    .with_hint("retry later");
    validate_definition(
        &schema,
        "ToolFailure",
        &serde_json::to_value(&failure).unwrap(),
    );

    let record = FailureRecord::from_error(
        &enriched_err,
        FailureOrigin::Policy,
        ErrorDisposition::DenyAction,
        SideEffectState::NotStarted,
        ErrorVisibility::Both,
    );
    validate_definition(
        &schema,
        "FailureRecord",
        &serde_json::to_value(&record).unwrap(),
    );

    let mut info = SessionInfo::default();
    info.last_error = Some(record);
    validate_definition(
        &schema,
        "SessionInfo",
        &serde_json::to_value(&info).unwrap(),
    );

    let result = ToolResult::synthetic_error_kind(ErrorKind::UserRejected, "denied")
        .with_failure(failure.clone());
    validate_definition(
        &schema,
        "ToolResult",
        &serde_json::to_value(&result).unwrap(),
    );

    let block = ContentBlock::ToolResult {
        tool_call_id: "call-1".into(),
        tool_name: Some("write".into()),
        content: vec![ContentBlock::text("denied")],
        is_error: true,
        synthetic: true,
        failure: Some(failure),
    };
    validate_definition(
        &schema,
        "ToolResultBlock",
        &serde_json::to_value(&block).unwrap(),
    );

    for (def_name, expected) in [
        (
            "FailureOrigin",
            vec![
                serde_json::to_value(FailureOrigin::Provider).unwrap(),
                serde_json::to_value(FailureOrigin::Tool).unwrap(),
                serde_json::to_value(FailureOrigin::Environment).unwrap(),
                serde_json::to_value(FailureOrigin::Harness).unwrap(),
                serde_json::to_value(FailureOrigin::Policy).unwrap(),
                serde_json::to_value(FailureOrigin::Session).unwrap(),
                serde_json::to_value(FailureOrigin::Extension).unwrap(),
                serde_json::to_value(FailureOrigin::Delegation).unwrap(),
                serde_json::to_value(FailureOrigin::Protocol).unwrap(),
                serde_json::to_value(FailureOrigin::User).unwrap(),
            ],
        ),
        (
            "ErrorDisposition",
            vec![
                serde_json::to_value(ErrorDisposition::RespondToModel).unwrap(),
                serde_json::to_value(ErrorDisposition::RetryTransient).unwrap(),
                serde_json::to_value(ErrorDisposition::CompactAndRetry).unwrap(),
                serde_json::to_value(ErrorDisposition::AskUser).unwrap(),
                serde_json::to_value(ErrorDisposition::DenyAction).unwrap(),
                serde_json::to_value(ErrorDisposition::AbortTurn).unwrap(),
                serde_json::to_value(ErrorDisposition::HostOnly).unwrap(),
            ],
        ),
        (
            "SideEffectState",
            vec![
                serde_json::to_value(SideEffectState::NotStarted).unwrap(),
                serde_json::to_value(SideEffectState::None).unwrap(),
                serde_json::to_value(SideEffectState::Committed).unwrap(),
                serde_json::to_value(SideEffectState::Unknown).unwrap(),
            ],
        ),
        (
            "ErrorVisibility",
            vec![
                serde_json::to_value(ErrorVisibility::Model).unwrap(),
                serde_json::to_value(ErrorVisibility::User).unwrap(),
                serde_json::to_value(ErrorVisibility::Both).unwrap(),
                serde_json::to_value(ErrorVisibility::AuditOnly).unwrap(),
            ],
        ),
    ] {
        assert_eq!(
            schema["definitions"][def_name]["enum"].as_array().unwrap(),
            &expected,
            "enum mismatch for {def_name}"
        );
    }
}

#[test]
fn ui_render_descriptor_accepts_group_fields() {
    let schema = protocol_schema();
    let mut descriptor = sample_render_descriptor();
    descriptor.group_key = Some("file_edits".to_string());
    descriptor.group_label = Some("File Edits".to_string());
    let value = serde_json::to_value(&descriptor).unwrap();
    assert_eq!(value["group_key"], json!("file_edits"));
    assert_eq!(value["group_label"], json!("File Edits"));
    validate_definition(&schema, "UiRenderDescriptor", &value);

    // Ensure group_key and group_label are explicitly declared with string schema.
    let props = schema["definitions"]["UiRenderDescriptor"]["properties"]
        .as_object()
        .unwrap();
    assert_eq!(props["group_key"]["type"], json!("string"));
    assert_eq!(props["group_label"]["type"], json!("string"));

    let mut invalid = value.clone();
    invalid["group_key"] = json!(123);
    assert!(!matches(
        &schema,
        &schema["definitions"]["UiRenderDescriptor"],
        &invalid
    ));
}

#[test]
fn extension_ui_action_resolve_and_resource_message_schemas_match() {
    let schema = protocol_schema();
    let action = loom_protocol::ui::UiAction {
        id: "confirm".to_string(),
        label: "Confirm".to_string(),
        style: loom_protocol::ui::UiActionStyle::Primary,
    };
    validate_definition(&schema, "UiAction", &serde_json::to_value(&action).unwrap());

    let resolve = loom_protocol::ExtensionUiResolveParams {
        session_id: "s1".to_string(),
        request_id: "r1".to_string(),
        action: loom_protocol::ExtensionUiAction::Submitted,
        action_id: Some("confirm".to_string()),
        values: Default::default(),
    };
    validate_definition(
        &schema,
        "ExtensionUiResolveParams",
        &serde_json::to_value(&resolve).unwrap(),
    );

    let msg_params = loom_protocol::ui::ExtensionUiResourceMessageParams {
        session_id: "s1".to_string(),
        uri: "ui://ext/panel".to_string(),
        message: loom_protocol::ui_descriptors::UiResourceMessage::request(
            1,
            "ext/ext/ping",
            Some(json!({})),
        ),
    };
    validate_definition(
        &schema,
        "ExtensionUiResourceMessageParams",
        &serde_json::to_value(&msg_params).unwrap(),
    );

    let msg_result = loom_protocol::ui::ExtensionUiResourceMessageResult {
        delivered: true,
        response: None,
    };
    validate_definition(
        &schema,
        "ExtensionUiResourceMessageResult",
        &serde_json::to_value(&msg_result).unwrap(),
    );
}
