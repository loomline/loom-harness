use loom_protocol::*;
use serde_json::json;

fn descriptor(extension: &str, id: &str, slot: UiSlot, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: extension.into(),
        id: id.into(),
        slot,
        text: text.into(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

fn render_descriptor() -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: "ext".into(),
        kind: UiRenderKind::Message,
        custom_type: "card".into(),
        fallback_text: "plain fallback".into(),
        title: Some("Card".into()),
        label: None,
        accent: Some("accent".into()),
        structured_content: Some(json!({"rows": [1, 2, 3]})),
        slots: None,
        group_key: None,
        group_label: None,
    }
}

fn resource() -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: "ui://ext/panel".into(),
        extension: "ext".into(),
        title: Some("Panel".into()),
        fallback_text: "panel fallback".into(),
        structured_content: Some(json!({"label": "panel"})),
        csp: UiCspPolicy {
            script_src: vec!["https://cdn.example.com".into()],
            connect_src: vec!["https://api.example.com:8443".into()],
            style_src: vec![],
            img_src: vec![],
        },
        permissions: vec![UiResourcePermission::ReadSession],
    }
}

#[test]
fn descriptor_serde_and_validation() {
    let mut d = descriptor("loom-goal", "goal", UiSlot::Footer, "active 1/2");
    d.level = Some(UiDescriptorLevel::Success);
    d.progress = Some(UiDescriptorProgress {
        current: 1,
        total: Some(2),
    });
    d.ephemeral = true;
    let value = serde_json::to_value(&d).unwrap();
    assert_eq!(value["slot"], "footer");
    assert_eq!(value["level"], "success");
    assert_eq!(value["ephemeral"], true);
    let roundtrip: UiDescriptor = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, d);
    validate_ui_descriptor(&d).unwrap();

    let mut unknown = serde_json::to_value(&d).unwrap();
    unknown["bogus"] = json!(true);
    assert!(serde_json::from_value::<UiDescriptor>(unknown).is_err());

    d.text = "   ".into();
    let error = validate_ui_descriptor(&d).unwrap_err();
    assert_eq!(
        error.details.unwrap()["reason"],
        REASON_INVALID_UI_DESCRIPTOR
    );
}

#[test]
fn descriptor_bounds_and_collection_duplicates() {
    let mut d = descriptor("ext", "id", UiSlot::Status, "text");
    d.progress = Some(UiDescriptorProgress {
        current: 3,
        total: Some(2),
    });
    assert!(validate_ui_descriptor(&d).is_err());
    d.progress = Some(UiDescriptorProgress {
        current: 0,
        total: Some(0),
    });
    assert!(validate_ui_descriptor(&d).is_err());

    let mut long = descriptor(
        "ext",
        "id",
        UiSlot::Status,
        &"x".repeat(MAX_UI_TEXT_BYTES + 1),
    );
    long.text.push('x');
    assert!(validate_ui_descriptor(&long).is_err());

    let duplicates = vec![
        descriptor("ext", "a", UiSlot::Status, "one"),
        descriptor("ext", "a", UiSlot::Footer, "two"),
    ];
    let error = validate_ui_descriptors(&duplicates).unwrap_err();
    assert_eq!(
        error.details.unwrap()["reason"],
        REASON_INVALID_UI_DESCRIPTOR
    );

    let distinct = vec![
        descriptor("ext", "a", UiSlot::Status, "one"),
        descriptor("other", "a", UiSlot::Status, "two"),
    ];
    validate_ui_descriptors(&distinct).unwrap();
}

#[test]
fn render_descriptor_bounds_and_structured_content_cap() {
    let r = render_descriptor();
    validate_ui_render_descriptor(&r).unwrap();

    let mut huge = r.clone();
    huge.structured_content =
        Some(json!({"blob": "x".repeat(MAX_UI_STRUCTURED_CONTENT_BYTES + 1)}));
    assert!(validate_ui_render_descriptor(&huge).is_err());

    let mut empty = r.clone();
    empty.fallback_text = "".into();
    assert!(validate_ui_render_descriptor(&empty).is_err());

    let duplicate = vec![r.clone(), r.clone()];
    assert!(validate_ui_render_descriptors(&duplicate).is_err());
    validate_ui_render_descriptors(&[r]).unwrap();
}

#[test]
fn client_capabilities_parse_legacy_and_object_forms() {
    assert_eq!(
        parse_client_ui_capabilities(None).unwrap(),
        ClientUiCapabilities::none()
    );
    assert_eq!(
        parse_client_ui_capabilities(Some(&json!({"extension_ui": false}))).unwrap(),
        ClientUiCapabilities::none()
    );
    let legacy = parse_client_ui_capabilities(Some(&json!({"extension_ui": true}))).unwrap();
    assert_eq!(legacy.slots, UiCapabilitySlot::ALL.into_iter().collect());
    assert!(legacy.modals);
    assert!(!legacy.rich_ui);
    assert!(!legacy.ui_resources);
    assert!(legacy.supports_slot(UiSlot::Toast));
    assert!(legacy.supports_render());
    assert!(legacy.supports_interactive_modal());

    let unsupported = ui_unsupported("rich ui disabled");
    assert_eq!(unsupported.kind, loom_core::ErrorKind::InvalidRequest);
    assert_eq!(unsupported.message, "rich ui disabled");
    assert_eq!(
        unsupported.details,
        Some(json!({"reason": REASON_UI_UNSUPPORTED}))
    );

    let object = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": {
            "slots": ["status", "footer", "render"],
            "rich_ui": true,
            "ui_resources": true,
            "future": 1
        },
        "other": "ignored"
    })))
    .unwrap();
    assert!(object.supports_slot(UiSlot::Status));
    assert!(object.supports_slot(UiSlot::Footer));
    assert!(object.supports_render());
    assert!(!object.supports_slot(UiSlot::Toast));
    assert!(object.supports_resources());

    let missing_slots = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": {"rich_ui": true, "ui_resources": true}
    })))
    .unwrap();
    assert!(missing_slots.slots.is_empty());
    assert!(!missing_slots.supports_render());
    assert!(missing_slots.supports_resources());
    assert!(
        !parse_client_ui_capabilities(Some(&json!({"extension_ui": {"rich_ui": true}})))
            .unwrap()
            .supports_resources()
    );

    assert!(parse_client_ui_capabilities(Some(&json!({"extension_ui": "yes"}))).is_err());
    assert!(
        parse_client_ui_capabilities(Some(&json!({"extension_ui": {"slots": ["bogus"]}}))).is_err()
    );
}

#[test]
fn resource_declaration_validation_enforces_uri_csp_and_permissions() {
    let r = resource();
    validate_ui_resource_declaration(&r).unwrap();
    validate_ui_resources(std::slice::from_ref(&r)).unwrap();

    let mut wrong_scheme = r.clone();
    wrong_scheme.uri = "https://ext/panel".into();
    assert!(validate_ui_resource_declaration(&wrong_scheme).is_err());

    let mut wrong_extension = r.clone();
    wrong_extension.uri = "ui://other/panel".into();
    assert!(validate_ui_resource_declaration(&wrong_extension).is_err());

    let mut wildcard = r.clone();
    wildcard.csp.script_src = vec!["*".into()];
    assert!(validate_ui_resource_declaration(&wildcard).is_err());

    let mut http = r.clone();
    http.csp.connect_src = vec!["http://api.example.com".into()];
    assert!(validate_ui_resource_declaration(&http).is_err());

    let mut inline = r.clone();
    inline.csp.script_src = vec!["'unsafe-inline'".into()];
    assert!(validate_ui_resource_declaration(&inline).is_err());

    let mut empty_fallback = r.clone();
    empty_fallback.fallback_text = String::new();
    assert!(validate_ui_resource_declaration(&empty_fallback).is_err());

    let mut huge = r.clone();
    huge.structured_content =
        Some(json!({"blob": "x".repeat(MAX_UI_STRUCTURED_CONTENT_BYTES + 1)}));
    assert!(validate_ui_resource_declaration(&huge).is_err());

    let error = validate_ui_resource_declaration(&wildcard).unwrap_err();
    assert_eq!(error.details.unwrap()["reason"], REASON_INVALID_UI_RESOURCE);
}

#[test]
fn resource_message_validation_checks_jsonrpc_shape_and_method_allowlist() {
    let request = UiResourceMessage::request(
        1,
        "tools/call",
        Some(json!({"name": "echo", "arguments": {}})),
    );
    validate_ui_resource_message(&request).unwrap();
    validate_ui_resource_message(&UiResourceMessage::notification(
        "ui/notifications/message",
        Some(json!({"text": "hello"})),
    ))
    .unwrap();
    validate_ui_resource_message(&UiResourceMessage::result(json!(1), json!({"ok": true})))
        .unwrap();

    let bad_method = UiResourceMessage::request(1, "shell/exec", None);
    assert!(validate_ui_resource_message(&bad_method).is_err());

    let mut bad_version = request.clone();
    bad_version.jsonrpc = "1.0".into();
    assert!(validate_ui_resource_message(&bad_version).is_err());

    let mut both = request.clone();
    both.result = Some(json!(null));
    assert!(validate_ui_resource_message(&both).is_err());

    let mut notification_with_id = UiResourceMessage::notification("ui/notifications/ping", None);
    notification_with_id.id = Some(json!("n1"));
    assert!(validate_ui_resource_message(&notification_with_id).is_err());

    let mut huge = request.clone();
    huge.params = Some(json!({"blob": "x".repeat(MAX_UI_RESOURCE_MESSAGE_BYTES)}));
    assert!(validate_ui_resource_message(&huge).is_err());
}

#[test]
fn snapshot_and_event_carry_descriptor_fields_with_skip_empty() {
    let snapshot = Snapshot {
        session_id: "s1".into(),
        log_epoch: 1,
        seq: 2,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: vec![],
        history_cursor: None,
        pending_interactions: vec![],
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: vec![],
        ui_descriptors: vec![descriptor("ext", "goal", UiSlot::Status, "working")],
        ui_render_descriptors: vec![render_descriptor()],
        ui_resources: vec![resource()],
        themes: vec![],
        queued_inputs: vec![],
        diagnostics: vec![],
    };
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["ui_descriptors"][0]["slot"], "status");
    assert_eq!(value["ui_render_descriptors"][0]["kind"], "message");
    assert_eq!(value["ui_resources"][0]["uri"], "ui://ext/panel");

    let empty = Snapshot {
        ui_descriptors: vec![],
        ui_render_descriptors: vec![],
        ui_resources: vec![],
        ..snapshot
    };
    let value = serde_json::to_value(&empty).unwrap();
    assert!(value.get("ui_descriptors").is_none());
    assert!(value.get("ui_render_descriptors").is_none());
    assert!(value.get("ui_resources").is_none());

    let event = SessionEvent::UiDescriptors {
        descriptors: vec![descriptor("ext", "goal", UiSlot::Toast, "done")],
        render_descriptors: vec![],
    };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value["type"], "ui_descriptors");
    let roundtrip: SessionEvent = serde_json::from_value(value).unwrap();
    assert_eq!(roundtrip, event);
}

#[test]
fn ui_capability_schemas_include_all_slots_and_modals() {
    let schema = protocol_schema();
    let expected_slots: Vec<_> = UiCapabilitySlot::ALL
        .iter()
        .map(|slot| json!(slot.as_str()))
        .collect();
    assert_eq!(expected_slots.len(), 8);

    assert_eq!(
        schema["definitions"]["ClientUiCapabilities"]["properties"]["slots"]["items"]["enum"],
        json!(expected_slots)
    );
    assert_eq!(
        schema["definitions"]["ClientUiCapabilities"]["properties"]["modals"]["type"],
        json!("boolean")
    );
    assert_eq!(
        schema["definitions"]["InitializeCapabilities"]["properties"]["slots"]["items"]["enum"],
        json!(expected_slots)
    );
    assert_eq!(
        schema["definitions"]["InitializeCapabilities"]["properties"]["modals"]["type"],
        json!("boolean")
    );
    assert_eq!(
        schema["definitions"]["ServerCapabilities"]["properties"]["ui_descriptors"]["items"]["enum"],
        json!(expected_slots)
    );

    let parsed = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": {
            "slots": expected_slots,
            "modals": true,
            "rich_ui": false,
            "ui_resources": true
        }
    })))
    .unwrap();
    assert_eq!(parsed.slots.len(), 8);
    assert!(parsed.supports_interactive_modal());
    assert!(parsed.supports_resources());
}
