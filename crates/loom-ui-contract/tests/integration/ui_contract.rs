use std::collections::BTreeMap;

use loom_ui_contract::{
    ClientUiCapabilities, ExtensionStateLevel, ExtensionStateStatus, ExtensionUiAction,
    ExtensionUiHandle, ExtensionUiResponse, MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES,
    MAX_UI_DEPTH, MAX_UI_DESCRIPTOR_BYTES, MAX_UI_DESCRIPTOR_LINE_BYTES, MAX_UI_DESCRIPTOR_LINES,
    MAX_UI_DESCRIPTORS, MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_LIST_ITEMS, MAX_UI_NODES,
    MAX_UI_OPTIONS, MAX_UI_RENDER_DESCRIPTORS, MAX_UI_RESOURCE_MESSAGE_BYTES,
    MAX_UI_RESOURCE_PERMISSIONS, MAX_UI_RESOURCES, MAX_UI_STRUCTURED_CONTENT_BYTES,
    MAX_UI_TEXT_BYTES, MAX_UI_VALUE_BYTES, MAX_UI_VALUES, REASON_INVALID_UI_DESCRIPTOR,
    REASON_INVALID_UI_DOCUMENT, REASON_INVALID_UI_RESOURCE, REASON_INVALID_UI_VALUES,
    REASON_UI_UNSUPPORTED, UiCapabilitySlot, UiContractError, UiCspPolicy, UiDescriptor,
    UiDescriptorLevel, UiDescriptorProgress, UiDocument, UiListItem, UiNode, UiRenderDescriptor,
    UiRenderKind, UiResourceDeclaration, UiResourceError, UiResourceMessage, UiResourcePermission,
    UiSlot, parse_client_ui_capabilities, parse_ui_resource_uri, validate_render_custom_type,
    validate_ui_descriptor, validate_ui_descriptor_id, validate_ui_descriptors,
    validate_ui_document, validate_ui_render_descriptor, validate_ui_render_descriptors,
    validate_ui_resource_declaration, validate_ui_resource_message, validate_ui_resources,
    validate_ui_response, validate_ui_values,
};
use serde_json::{Value, json};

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

fn render_descriptor(ext: &str, kind: UiRenderKind, custom_type: &str) -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: ext.into(),
        kind,
        custom_type: custom_type.into(),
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

fn resource(ext: &str, path: &str) -> UiResourceDeclaration {
    UiResourceDeclaration {
        uri: format!("ui://{ext}/{path}"),
        extension: ext.into(),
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
fn error_constructors_and_path_prefixing() {
    let err = UiContractError::invalid(REASON_INVALID_UI_DESCRIPTOR, "id", "bad id");
    assert_eq!(err.reason, REASON_INVALID_UI_DESCRIPTOR);
    assert_eq!(err.path.as_deref(), Some("id"));
    assert_eq!(err.to_string(), "bad id");

    let prefixed = err.with_prefixed_path("ui_descriptors[2]");
    assert_eq!(prefixed.path.as_deref(), Some("ui_descriptors[2].id"));

    let unsupported = UiContractError::unsupported("no rich ui");
    assert_eq!(unsupported.reason, REASON_UI_UNSUPPORTED);
    assert_eq!(unsupported.path, None);
    assert_eq!(unsupported.to_string(), "no rich ui");
    assert_eq!(
        unsupported.with_prefixed_path("root").path.as_deref(),
        Some("root")
    );
}

#[test]
fn document_serde_and_handle_roundtrip() {
    let doc = UiDocument {
        title: Some("Setup".into()),
        body: vec![
            UiNode::Text {
                text: "Welcome".into(),
                link: Some("https://example.com".into()),
            },
            UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "api_key".into(),
                        label: "API Key".into(),
                        placeholder: Some("sk-...".into()),
                        default: None,
                        secret: true,
                        multiline: false,
                    },
                    UiNode::Select {
                        id: "env".into(),
                        label: "Environment".into(),
                        options: vec!["dev".into(), "prod".into()],
                        default: Some("dev".into()),
                    },
                    UiNode::Confirm {
                        id: "ok".into(),
                        label: "Continue?".into(),
                        default: Some(true),
                    },
                ],
                submit_label: Some("Save".into()),
            },
            UiNode::List {
                items: vec![UiListItem {
                    label: "Docs".into(),
                    detail: Some("Reference".into()),
                    link: Some("http://example.com/docs".into()),
                }],
            },
            UiNode::Progress {
                label: Some("Step".into()),
                current: 1,
                total: Some(3),
            },
        ],
        actions: Vec::new(),
    };
    validate_ui_document(&doc).unwrap();
    let encoded = serde_json::to_value(&doc).unwrap();
    // False booleans are omitted on the wire.
    assert!(encoded["body"][1]["fields"][0].get("multiline").is_none());
    let decoded: UiDocument = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, doc);

    let mut unknown = serde_json::to_value(&doc).unwrap();
    unknown["extra"] = json!(1);
    assert!(serde_json::from_value::<UiDocument>(unknown).is_err());

    let handle = ExtensionUiHandle {
        request_id: "req-1".into(),
        extension: "demo".into(),
        generation: 7,
    };
    let h_val = serde_json::to_value(&handle).unwrap();
    assert_eq!(
        serde_json::from_value::<ExtensionUiHandle>(h_val).unwrap(),
        handle
    );
}

#[test]
fn document_validation_edge_cases() {
    // Duplicate interactive id.
    let dup = UiDocument {
        title: None,
        body: vec![
            UiNode::Confirm {
                id: "same".into(),
                label: "A".into(),
                default: None,
            },
            UiNode::Confirm {
                id: "same".into(),
                label: "B".into(),
                default: None,
            },
        ],
        actions: Vec::new(),
    };
    let err = validate_ui_document(&dup).unwrap_err();
    assert_eq!(err.reason, REASON_INVALID_UI_DOCUMENT);
    assert_eq!(err.path.as_deref(), Some("body[1].id"));

    // Invalid id syntax and length.
    for bad_id in ["", "1abc", "bad.id", &"a".repeat(MAX_UI_ID_BYTES + 1)] {
        let doc = UiDocument {
            title: None,
            body: vec![UiNode::Confirm {
                id: bad_id.into(),
                label: "A".into(),
                default: None,
            }],
            actions: Vec::new(),
        };
        assert_eq!(
            validate_ui_document(&doc).unwrap_err().reason,
            REASON_INVALID_UI_DOCUMENT
        );
    }

    // Bad links.
    for bad_link in [
        "javascript:alert(1)",
        "https://",
        "https://example.com/a b",
        "https://example.com/\n",
    ] {
        let doc = UiDocument {
            title: None,
            body: vec![UiNode::Text {
                text: "hi".into(),
                link: Some(bad_link.into()),
            }],
            actions: Vec::new(),
        };
        assert_eq!(
            validate_ui_document(&doc).unwrap_err().reason,
            REASON_INVALID_UI_DOCUMENT
        );
    }

    // Depth overflow (MAX_UI_DEPTH + 1).
    let mut nested = UiNode::Text {
        text: "leaf".into(),
        link: None,
    };
    for _ in 0..MAX_UI_DEPTH {
        nested = UiNode::Row {
            children: vec![nested],
        };
    }
    let deep = UiDocument {
        title: None,
        body: vec![nested],
        actions: Vec::new(),
    };
    assert_eq!(
        validate_ui_document(&deep).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );

    // Node count overflow.
    let many = UiDocument {
        title: None,
        body: (0..=MAX_UI_NODES)
            .map(|_| UiNode::Text {
                text: "x".into(),
                link: None,
            })
            .collect(),
        actions: Vec::new(),
    };
    assert_eq!(
        validate_ui_document(&many).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );

    // Select validation: empty, too many, default missing.
    for (options, default) in [
        (vec![], None),
        (
            (0..=MAX_UI_OPTIONS).map(|i| format!("o{i}")).collect(),
            None,
        ),
        (vec!["a".into()], Some("b".into())),
    ] {
        let doc = UiDocument {
            title: None,
            body: vec![UiNode::Select {
                id: "sel".into(),
                label: "Pick".into(),
                options,
                default,
            }],
            actions: Vec::new(),
        };
        assert_eq!(
            validate_ui_document(&doc).unwrap_err().reason,
            REASON_INVALID_UI_DOCUMENT
        );
    }

    // List item overflow.
    let long_list = UiDocument {
        title: None,
        body: vec![UiNode::List {
            items: (0..=MAX_UI_LIST_ITEMS)
                .map(|i| UiListItem {
                    label: format!("i{i}"),
                    detail: None,
                    link: None,
                })
                .collect(),
        }],
        actions: Vec::new(),
    };
    assert_eq!(
        validate_ui_document(&long_list).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );

    // Progress bounds.
    for (current, total) in [(0, Some(0)), (3, Some(2))] {
        let doc = UiDocument {
            title: None,
            body: vec![UiNode::Progress {
                label: None,
                current,
                total,
            }],
            actions: Vec::new(),
        };
        assert_eq!(
            validate_ui_document(&doc).unwrap_err().reason,
            REASON_INVALID_UI_DOCUMENT
        );
    }

    // Total document byte cap.
    let huge = UiDocument {
        title: None,
        body: (0..20)
            .map(|_| UiNode::Text {
                text: "x".repeat(MAX_UI_TEXT_BYTES),
                link: None,
            })
            .collect(),
        actions: Vec::new(),
    };
    assert!(serde_json::to_vec(&huge).unwrap().len() > MAX_UI_DOCUMENT_BYTES);
    assert_eq!(
        validate_ui_document(&huge).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );
}

#[test]
fn values_and_response_validation_edge_cases() {
    let mut ok = BTreeMap::new();
    ok.insert("name".into(), json!("alice"));
    ok.insert("count".into(), json!(42));
    ok.insert("enabled".into(), json!(true));
    ok.insert("empty".into(), Value::Null);
    validate_ui_values(&ok).unwrap();
    validate_ui_response(&ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: ok,
        action_id: None,
    })
    .unwrap();

    // Objects rejected; arrays of non-strings rejected.
    for bad in [json!([1, 2]), json!({"a": 1})] {
        let mut map = BTreeMap::new();
        map.insert("k".into(), bad);
        let err = validate_ui_values(&map).unwrap_err();
        assert_eq!(err.reason, REASON_INVALID_UI_VALUES);
        assert!(
            err.path.as_deref() == Some("values.k") || err.path.as_deref() == Some("values.k[0]")
        );
    }

    // Bad key syntax.
    let mut bad_key = BTreeMap::new();
    bad_key.insert("1bad".into(), json!(true));
    assert_eq!(
        validate_ui_values(&bad_key).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );

    // Oversized string value.
    let mut long_val = BTreeMap::new();
    long_val.insert("k".into(), json!("x".repeat(MAX_UI_VALUE_BYTES + 1)));
    assert_eq!(
        validate_ui_values(&long_val).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );

    // Too many keys.
    let too_many: BTreeMap<String, Value> = (0..=MAX_UI_VALUES)
        .map(|i| (format!("k{i}"), json!(i)))
        .collect();
    assert_eq!(
        validate_ui_values(&too_many).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );

    // Total serialized bytes overflow (64 keys * 2000 bytes > 64 KiB).
    let too_big: BTreeMap<String, Value> = (0..MAX_UI_VALUES)
        .map(|i| (format!("k{i}"), json!("x".repeat(2000))))
        .collect();
    assert!(serde_json::to_vec(&too_big).unwrap().len() > MAX_UI_DOCUMENT_BYTES);
    assert_eq!(
        validate_ui_values(&too_big).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );
}

#[test]
fn descriptor_and_render_descriptor_validation() {
    let mut d = descriptor("loom-goal", "goal", UiSlot::Footer, "active 1/2");
    d.level = Some(UiDescriptorLevel::Success);
    d.progress = Some(UiDescriptorProgress {
        current: 1,
        total: Some(2),
    });
    d.ephemeral = true;
    validate_ui_descriptor(&d).unwrap();
    let encoded = serde_json::to_value(&d).unwrap();
    assert_eq!(serde_json::from_value::<UiDescriptor>(encoded).unwrap(), d);

    validate_ui_descriptor_id("status-1").unwrap();
    assert!(validate_ui_descriptor_id("bad.id").is_err());
    validate_render_custom_type("ext:card.v1").unwrap();
    assert!(validate_render_custom_type("1invalid").is_err());

    // Blank fallback text rejected.
    let mut blank = d.clone();
    blank.text = "   ".into();
    assert_eq!(
        validate_ui_descriptor(&blank).unwrap_err().reason,
        REASON_INVALID_UI_DESCRIPTOR
    );

    // Duplicate (extension, id) rejected with prefixed path.
    let dup = vec![
        descriptor("ext", "a", UiSlot::Status, "one"),
        descriptor("ext", "a", UiSlot::Footer, "two"),
    ];
    let err = validate_ui_descriptors(&dup).unwrap_err();
    assert_eq!(err.reason, REASON_INVALID_UI_DESCRIPTOR);
    assert_eq!(err.path.as_deref(), Some("ui_descriptors[1]"));

    // Count overflow rejected.
    let too_many: Vec<UiDescriptor> = (0..=MAX_UI_DESCRIPTORS)
        .map(|i| descriptor("ext", &format!("id{i}"), UiSlot::Status, "ok"))
        .collect();
    assert_eq!(
        validate_ui_descriptors(&too_many).unwrap_err().reason,
        REASON_INVALID_UI_DESCRIPTOR
    );

    // Total byte cap enforced across collection even when each entry is valid.
    let big_text = "x".repeat(MAX_UI_TEXT_BYTES);
    let oversized: Vec<UiDescriptor> = (0..20)
        .map(|i| descriptor("ext", &format!("id{i}"), UiSlot::Widget, &big_text))
        .collect();
    assert!(serde_json::to_vec(&oversized).unwrap().len() > MAX_UI_DESCRIPTOR_BYTES);
    assert_eq!(
        validate_ui_descriptors(&oversized).unwrap_err().reason,
        REASON_INVALID_UI_DESCRIPTOR
    );

    // Render descriptors.
    let r = render_descriptor("ext", UiRenderKind::Message, "card");
    validate_ui_render_descriptor(&r).unwrap();
    validate_ui_render_descriptors(std::slice::from_ref(&r)).unwrap();
    assert_eq!(
        validate_ui_render_descriptors(&[r.clone(), r.clone()])
            .unwrap_err()
            .path
            .as_deref(),
        Some("ui_render_descriptors[1]")
    );

    let mut huge_content = r;
    huge_content.structured_content =
        Some(json!({"blob": "x".repeat(MAX_UI_STRUCTURED_CONTENT_BYTES + 1)}));
    assert_eq!(
        validate_ui_render_descriptor(&huge_content)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_DESCRIPTOR
    );

    let too_many_renders: Vec<UiRenderDescriptor> = (0..=MAX_UI_RENDER_DESCRIPTORS)
        .map(|i| render_descriptor("ext", UiRenderKind::Tool, &format!("t{i}")))
        .collect();
    assert_eq!(
        validate_ui_render_descriptors(&too_many_renders)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_DESCRIPTOR
    );

    // Optional group_key / group_label omit when None, round-trip when Some, and validate bounds.
    let omitted = serde_json::to_value(render_descriptor("ext", UiRenderKind::Tool, "t")).unwrap();
    assert!(omitted.get("group_key").is_none());
    assert!(omitted.get("group_label").is_none());

    let mut grouped = render_descriptor("ext", UiRenderKind::Tool, "lookup");
    grouped.group_key = Some("lookup".into());
    grouped.group_label = Some("Lookups".into());
    validate_ui_render_descriptor(&grouped).unwrap();
    let encoded_grouped = serde_json::to_value(&grouped).unwrap();
    assert_eq!(encoded_grouped["group_key"], "lookup");
    assert_eq!(encoded_grouped["group_label"], "Lookups");
    assert_eq!(
        serde_json::from_value::<UiRenderDescriptor>(encoded_grouped).unwrap(),
        grouped
    );

    let mut bad_key = grouped.clone();
    bad_key.group_key = Some("1bad key".into());
    assert_eq!(
        validate_ui_render_descriptor(&bad_key)
            .unwrap_err()
            .path
            .as_deref(),
        Some("group_key")
    );

    let mut bad_label = grouped;
    bad_label.group_label = Some("x".repeat(MAX_UI_TEXT_BYTES + 1));
    assert_eq!(
        validate_ui_render_descriptor(&bad_label)
            .unwrap_err()
            .path
            .as_deref(),
        Some("group_label")
    );
}

#[test]
fn resource_uri_parsing_and_declaration_validation() {
    assert_eq!(
        parse_ui_resource_uri("ui://my-ext/panel/main").unwrap(),
        ("my-ext", "panel/main")
    );
    assert_eq!(
        parse_ui_resource_uri("ui://123/panel").unwrap(),
        ("123", "panel")
    );
    assert_eq!(
        parse_ui_resource_uri("ui://custom.ext.id/panel").unwrap(),
        ("custom.ext.id", "panel")
    );
    for bad in [
        "https://ext/panel",
        "ui://ext",
        "ui://ext/",
        "ui:///panel",
        "ui://./panel",
        "ui://../panel",
        "ui://.ext/panel",
        "ui://ext./panel",
        "ui://a..b/panel",
        "ui://bad ext/panel",
        "ui://ext/a\nb",
    ] {
        let err = parse_ui_resource_uri(bad).unwrap_err();
        assert_eq!(err.reason, REASON_INVALID_UI_RESOURCE, "uri={bad}");
        assert_eq!(err.path.as_deref(), Some("uri"));
    }

    let r = resource("ext", "panel");
    validate_ui_resource_declaration(&r).unwrap();
    validate_ui_resources(std::slice::from_ref(&r)).unwrap();

    // Authority mismatch rejected.
    let mut wrong_ext = r.clone();
    wrong_ext.uri = "ui://other/panel".into();
    assert_eq!(
        validate_ui_resource_declaration(&wrong_ext)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_RESOURCE
    );

    // CSP restrictions.
    for valid_origin in [
        "https://cdn.example.com",
        "https://example.com:8443",
        "https://[::1]:8443",
        "https://[::1]",
        "https://127.0.0.1:443",
    ] {
        let mut ok = r.clone();
        ok.csp.script_src = vec![valid_origin.into()];
        validate_ui_resource_declaration(&ok)
            .unwrap_or_else(|err| panic!("expected valid origin {valid_origin}: {err}"));
    }
    for bad_origin in [
        "http://cdn.example.com",
        "https://*.example.com",
        "https://cdn.example.com/path",
        "https://",
        "https://cdn.example.com bad",
        "https://a.com;default-src",
        "https://a.com,b.com",
        "https://a.com'x",
        "https://a.com\"x",
        "https://a.com\\x",
        "https://a.com?x=1",
        "https://a.com#f",
        "https://u@a.com",
        "https://a.com:",
        "https://a.com:0",
        "https://a.com:65536",
        "https://[::1]:0",
        "https://[::1",
        "https://[not-ipv6]",
        "https://-bad.example.com",
        "https://bad-.example.com",
        "https://a..b.example.com",
        "https://a.com.",
        "https://::1",
        &format!(
            "https://{}.example.com",
            "a".repeat(MAX_UI_CSP_ORIGIN_BYTES)
        ),
    ] {
        let mut bad = r.clone();
        bad.csp.script_src = vec![bad_origin.into()];
        assert_eq!(
            validate_ui_resource_declaration(&bad).unwrap_err().reason,
            REASON_INVALID_UI_RESOURCE,
            "origin={bad_origin}"
        );
    }

    let mut too_many_csp = r.clone();
    too_many_csp.csp.img_src = (0..=MAX_UI_CSP_ENTRIES)
        .map(|i| format!("https://img{i}.example.com"))
        .collect();
    assert_eq!(
        validate_ui_resource_declaration(&too_many_csp)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_RESOURCE
    );

    // Permissions limit.
    let mut too_many_perms = r.clone();
    too_many_perms.permissions =
        vec![UiResourcePermission::Network; MAX_UI_RESOURCE_PERMISSIONS + 1];
    assert_eq!(
        validate_ui_resource_declaration(&too_many_perms)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_RESOURCE
    );

    // Duplicate URIs and collection limits.
    assert_eq!(
        validate_ui_resources(&[r.clone(), r.clone()])
            .unwrap_err()
            .path
            .as_deref(),
        Some("ui_resources[1]")
    );
    let too_many_res: Vec<UiResourceDeclaration> = (0..=MAX_UI_RESOURCES)
        .map(|i| resource("ext", &format!("p{i}")))
        .collect();
    assert_eq!(
        validate_ui_resources(&too_many_res).unwrap_err().reason,
        REASON_INVALID_UI_RESOURCE
    );
}

#[test]
fn resource_message_validation() {
    validate_ui_resource_message(&UiResourceMessage::request(
        1,
        "ui/initialize",
        Some(json!({"version": "1"})),
    ))
    .unwrap();
    validate_ui_resource_message(&UiResourceMessage::notification(
        "ui/notifications/resize",
        Some(json!({"height": 200})),
    ))
    .unwrap();
    validate_ui_resource_message(&UiResourceMessage::result(json!(1), json!({"ok": true})))
        .unwrap();
    validate_ui_resource_message(&UiResourceMessage::error(
        json!("req-1"),
        UiResourceError {
            code: -32600,
            message: "bad request".into(),
            data: None,
        },
    ))
    .unwrap();

    // Wrong version, disallowed method, notification with id, response missing id.
    let mut bad_ver = UiResourceMessage::notification("ui/notifications/ping", None);
    bad_ver.jsonrpc = "1.0".into();
    assert!(validate_ui_resource_message(&bad_ver).is_err());

    assert!(
        validate_ui_resource_message(&UiResourceMessage::request(1, "shell/exec", None)).is_err()
    );

    let mut notif_with_id = UiResourceMessage::notification("ui/notifications/ping", None);
    notif_with_id.id = Some(json!(1));
    assert!(validate_ui_resource_message(&notif_with_id).is_err());

    let mut resp_no_id = UiResourceMessage::result(json!(1), json!({}));
    resp_no_id.id = None;
    assert!(validate_ui_resource_message(&resp_no_id).is_err());

    let mut both = UiResourceMessage::result(json!(1), json!({}));
    both.error = Some(UiResourceError {
        code: 1,
        message: "err".into(),
        data: None,
    });
    assert!(validate_ui_resource_message(&both).is_err());

    let huge = UiResourceMessage::result(
        json!(1),
        json!({"blob": "x".repeat(MAX_UI_RESOURCE_MESSAGE_BYTES)}),
    );
    assert!(validate_ui_resource_message(&huge).is_err());
}

#[test]
fn capabilities_fail_closed_modal_and_intersect() {
    assert_eq!(
        parse_client_ui_capabilities(None).unwrap(),
        ClientUiCapabilities::none()
    );
    assert_eq!(
        parse_client_ui_capabilities(Some(&json!(null))).unwrap(),
        ClientUiCapabilities::none()
    );
    assert_eq!(
        parse_client_ui_capabilities(Some(&json!({"extension_ui": false}))).unwrap(),
        ClientUiCapabilities::none()
    );

    // Legacy boolean true enables descriptor slots, render, and interactive
    // modals, never rich_ui/resources.
    let legacy = parse_client_ui_capabilities(Some(&json!({"extension_ui": true}))).unwrap();
    assert_eq!(legacy.slots, UiCapabilitySlot::ALL.into_iter().collect());
    assert!(legacy.modals);
    assert!(!legacy.rich_ui);
    assert!(!legacy.ui_resources);
    assert!(legacy.supports_slot(UiSlot::Status));
    assert!(legacy.supports_render());
    assert!(legacy.supports_interactive_modal());
    assert!(!legacy.supports_resources());

    // Structured object with omitted `slots` MUST fail closed (empty slots).
    let omitted_slots = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": { "rich_ui": true, "ui_resources": true }
    })))
    .unwrap();
    assert!(omitted_slots.slots.is_empty());
    assert!(!omitted_slots.modals);
    assert!(!omitted_slots.supports_slot(UiSlot::Status));
    assert!(!omitted_slots.supports_render());
    assert!(omitted_slots.supports_interactive_modal());
    assert!(omitted_slots.supports_resources());

    // Explicit modals-only client (under extension_ui or root).
    let modals_only = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": { "modals": true }
    })))
    .unwrap();
    assert!(modals_only.slots.is_empty());
    assert!(modals_only.modals);
    assert!(!modals_only.rich_ui);
    assert!(modals_only.is_enabled());
    assert!(modals_only.supports_interactive_modal());
    assert!(!modals_only.supports_resources());

    let root_modals = parse_client_ui_capabilities(Some(&json!({ "modals": true }))).unwrap();
    assert_eq!(root_modals, modals_only);

    // Empty object under `ui` fails closed completely.
    let empty_obj = parse_client_ui_capabilities(Some(&json!({"ui": {}}))).unwrap();
    assert_eq!(empty_obj, ClientUiCapabilities::none());
    assert!(!empty_obj.is_enabled());

    // Passive status-only client is NOT modal-capable.
    let status_only = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": { "slots": ["status"] }
    })))
    .unwrap();
    assert!(status_only.supports_slot(UiSlot::Status));
    assert!(!status_only.modals);
    assert!(!status_only.rich_ui);
    assert!(!status_only.supports_interactive_modal());
    assert!(!status_only.supports_resources());

    // Invalid forms error out.
    for bad in [
        json!({"extension_ui": "yes"}),
        json!({"extension_ui": {"slots": "status"}}),
        json!({"extension_ui": {"slots": [1]}}),
        json!({"extension_ui": {"slots": ["unknown"]}}),
        json!({"extension_ui": {"modals": "yes"}}),
        json!({"extension_ui": {"rich_ui": "yes"}}),
        json!({"extension_ui": {"ui_resources": 1}}),
    ] {
        assert_eq!(
            parse_client_ui_capabilities(Some(&bad)).unwrap_err().reason,
            REASON_INVALID_UI_DESCRIPTOR,
            "input={bad}"
        );
    }

    // Intersection semantics.
    let full = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": {
            "slots": ["status", "footer", "render"],
            "rich_ui": true,
            "ui_resources": true
        }
    })))
    .unwrap();

    let no_desc = full.intersect(false, true, true);
    assert!(no_desc.slots.is_empty());
    assert!(no_desc.modals);
    assert!(no_desc.supports_interactive_modal());
    assert!(no_desc.supports_resources());

    // Disabling rich_ui clears modals when self.modals is false, while
    // ui_resources stays independently controlled by allow_ui_resources.
    let no_rich = full.intersect(true, false, true);
    assert!(no_rich.supports_slot(UiSlot::Status));
    assert!(!no_rich.modals);
    assert!(!no_rich.supports_interactive_modal());
    assert!(no_rich.ui_resources);
    assert!(no_rich.supports_resources());

    // ui_resources works without rich_ui both directly and after intersect.
    let resources_only = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": { "ui_resources": true }
    })))
    .unwrap();
    assert!(!resources_only.rich_ui);
    assert!(resources_only.ui_resources);
    assert!(resources_only.supports_resources());
    assert!(!resources_only.supports_interactive_modal());
    let resources_only_allowed = resources_only.intersect(false, false, true);
    assert!(resources_only_allowed.ui_resources);
    assert!(resources_only_allowed.supports_resources());
    assert!(
        !resources_only_allowed
            .intersect(false, false, false)
            .is_enabled()
    );

    // modals works without rich_ui both directly and after intersect.
    let modals_no_rich = modals_only.intersect(true, false, false);
    assert!(modals_no_rich.modals);
    assert!(!modals_no_rich.rich_ui);
    assert!(modals_no_rich.supports_interactive_modal());

    let no_res = full.intersect(true, true, false);
    assert!(no_res.supports_interactive_modal());
    assert!(!no_res.ui_resources);
    assert!(!no_res.supports_resources());

    let none = full.intersect(false, false, false);
    assert!(!none.is_enabled());

    // Legacy true keeps modals when allow_descriptors is true, clears when false.
    let legacy_desc_only = legacy.intersect(true, false, false);
    assert!(legacy_desc_only.modals);
    assert!(legacy_desc_only.supports_interactive_modal());
    let legacy_blocked = legacy.intersect(false, true, true);
    assert!(!legacy_blocked.modals);
    assert!(!legacy_blocked.is_enabled());

    // Explicit modals + rich_ui: disabling rich_ui preserves modals if descriptors allowed.
    let both = parse_client_ui_capabilities(Some(&json!({
        "extension_ui": {
            "modals": true,
            "rich_ui": true,
            "ui_resources": true
        }
    })))
    .unwrap();
    let both_no_rich = both.intersect(true, false, true);
    assert!(both_no_rich.modals);
    assert!(!both_no_rich.rich_ui);
    assert!(both_no_rich.ui_resources);
    assert!(both_no_rich.supports_resources());
    assert!(both_no_rich.supports_interactive_modal());
    let both_no_desc = both.intersect(false, true, true);
    assert!(both_no_desc.modals);
    assert!(both_no_desc.rich_ui);
    assert!(both_no_desc.ui_resources);
    let both_res_only = both.intersect(false, false, true);
    assert!(!both_res_only.modals);
    assert!(both_res_only.ui_resources);
    assert!(both_res_only.is_enabled());
    let both_none = both.intersect(false, false, false);
    assert!(!both_none.modals);
    assert!(!both_none.ui_resources);
    assert!(!both_none.is_enabled());

    // Passive slot-only remains non-modal after intersection.
    let status_intersected = status_only.intersect(true, true, true);
    assert!(!status_intersected.modals);
    assert!(!status_intersected.supports_interactive_modal());
}

#[test]
fn extension_state_serde_roundtrip() {
    for (level, wire) in [
        (ExtensionStateLevel::Info, "info"),
        (ExtensionStateLevel::Warning, "warning"),
        (ExtensionStateLevel::Error, "error"),
        (ExtensionStateLevel::Success, "success"),
    ] {
        assert_eq!(level.as_str(), wire);
        let status = ExtensionStateStatus {
            text: format!("state {wire}"),
            level,
        };
        let encoded = serde_json::to_value(&status).unwrap();
        assert_eq!(encoded["level"], wire);
        let decoded: ExtensionStateStatus = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, status);
    }
    assert!(
        serde_json::from_value::<ExtensionStateStatus>(json!({
            "text": "bad",
            "level": "critical"
        }))
        .is_err()
    );
}

#[test]
fn markdown_node_and_multiline_editor_slots_validate_bounds() {
    let doc = UiDocument {
        title: Some("Plan".into()),
        body: vec![UiNode::Markdown {
            text: "# Heading\n\n- item".into(),
        }],
        actions: Vec::new(),
    };
    validate_ui_document(&doc).unwrap();
    let encoded = serde_json::to_value(&doc).unwrap();
    assert_eq!(encoded["body"][0]["type"], "markdown");
    let decoded: UiDocument = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, doc);

    let oversized_doc = UiDocument {
        title: None,
        body: vec![UiNode::Markdown {
            text: "x".repeat(MAX_UI_TEXT_BYTES + 1),
        }],
        actions: Vec::new(),
    };
    let err = validate_ui_document(&oversized_doc).unwrap_err();
    assert_eq!(err.reason, REASON_INVALID_UI_DOCUMENT);

    for (slot, wire) in [
        (UiSlot::AboveEditor, "above_editor"),
        (UiSlot::BelowEditor, "below_editor"),
    ] {
        assert_eq!(slot.as_str(), wire);
        assert_eq!(UiSlot::parse(wire), Some(slot));
        assert_eq!(
            UiCapabilitySlot::parse(wire).map(|c| c.as_str()),
            Some(wire)
        );
        let mut d = descriptor("ext", "widget", slot, "fallback");
        d.lines = vec!["line 1".into(), "line 2".into()];
        validate_ui_descriptor(&d).unwrap();
        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["slot"], wire);
        assert_eq!(json["lines"], json!(["line 1", "line 2"]));
    }

    let empty_lines = descriptor("ext", "widget", UiSlot::AboveEditor, "fallback");
    assert!(
        serde_json::to_value(&empty_lines)
            .unwrap()
            .get("lines")
            .is_none()
    );

    let mut too_many = descriptor("ext", "widget", UiSlot::AboveEditor, "fallback");
    too_many.lines = vec!["ok".into(); MAX_UI_DESCRIPTOR_LINES + 1];
    assert_eq!(
        validate_ui_descriptor(&too_many).unwrap_err().reason,
        REASON_INVALID_UI_DESCRIPTOR
    );

    let mut too_long = descriptor("ext", "widget", UiSlot::BelowEditor, "fallback");
    too_long.lines = vec!["z".repeat(MAX_UI_DESCRIPTOR_LINE_BYTES + 1)];
    assert_eq!(
        validate_ui_descriptor(&too_long).unwrap_err().reason,
        REASON_INVALID_UI_DESCRIPTOR
    );
}
