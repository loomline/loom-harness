use std::collections::BTreeMap;

use loom_core::ErrorKind;
use loom_protocol::*;
use serde_json::json;

fn text_node(text: &str) -> UiNode {
    UiNode::Text {
        text: text.to_string(),
        link: None,
    }
}

fn form_document() -> UiDocument {
    UiDocument {
        title: Some("Deploy".into()),
        body: vec![
            text_node("Choose a target"),
            UiNode::Form {
                fields: vec![
                    UiNode::Select {
                        id: "target".into(),
                        label: "Target".into(),
                        options: vec!["staging".into(), "prod".into()],
                        default: Some("staging".into()),
                    },
                    UiNode::Confirm {
                        id: "confirm".into(),
                        label: "Proceed?".into(),
                        default: Some(false),
                    },
                    UiNode::Input {
                        id: "tag".into(),
                        label: "Tag".into(),
                        placeholder: Some("v1".into()),
                        default: None,
                        secret: false,
                        multiline: false,
                    },
                ],
                submit_label: Some("Deploy".into()),
            },
        ],
        actions: Vec::new(),
    }
}

#[test]
fn methods_and_fixture_wire_shapes() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(methods::ALL.len(), 49);
    assert_eq!(methods::SESSION_UNSUBSCRIBE, "session/unsubscribe");
    assert!(methods::ALL.contains(&methods::SESSION_UNSUBSCRIBE));
    assert_eq!(methods::EXTENSION_UI_RESOLVE, "extension/ui/resolve");
    assert_eq!(methods::EXTENSION_UI_SHOW, "extension/ui/show");
    assert_eq!(methods::EXTENSION_UI_UPDATE, "extension/ui/update");
    assert_eq!(methods::EXTENSION_UI_CLOSE, "extension/ui/close");
    assert!(methods::ALL.contains(&methods::EXTENSION_UI_RESOLVE));

    let document = form_document();
    validate_ui_document(&document).unwrap();
    let wire = serde_json::to_value(&document).unwrap();
    assert_eq!(
        wire["body"][1],
        json!({
            "type": "form",
            "fields": [
                {"type": "select", "id": "target", "label": "Target",
                 "options": ["staging", "prod"], "default": "staging"},
                {"type": "confirm", "id": "confirm", "label": "Proceed?",
                 "default": false},
                {"type": "input", "id": "tag", "label": "Tag", "placeholder": "v1"}
            ],
            "submit_label": "Deploy"
        })
    );
    let decoded: UiDocument = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, document);

    let show = ExtensionUiShowParams {
        session_id: "session-1".into(),
        request_id: "req-1".into(),
        extension: "deploy-ext".into(),
        generation: 3,
        document: form_document(),
    };
    let value = serde_json::to_value(&show).unwrap();
    assert_eq!(value["session_id"], "session-1");
    assert_eq!(value["generation"], 3);
    assert_eq!(
        serde_json::from_value::<ExtensionUiShowParams>(value).unwrap(),
        show
    );

    let update = ExtensionUiUpdateParams {
        request_id: "req-1".into(),
        document: UiDocument {
            title: None,
            body: vec![UiNode::Progress {
                label: Some("Working".into()),
                current: 1,
                total: Some(3),
            }],
            actions: Vec::new(),
        },
    };
    serde_json::from_value::<ExtensionUiUpdateParams>(serde_json::to_value(&update).unwrap())
        .unwrap();

    let close = ExtensionUiCloseParams {
        request_id: "req-1".into(),
        reason: Some("timeout".into()),
    };
    let value = serde_json::to_value(&close).unwrap();
    assert_eq!(value, json!({"request_id": "req-1", "reason": "timeout"}));
    assert_eq!(
        serde_json::from_value::<ExtensionUiCloseParams>(value).unwrap(),
        close
    );

    let resolve = ExtensionUiResolveParams {
        session_id: "session-1".into(),
        request_id: "req-1".into(),
        action: ExtensionUiAction::Submitted,
        values: BTreeMap::from([("target".to_string(), json!("prod"))]),
        action_id: None,
    };
    let value = serde_json::to_value(&resolve).unwrap();
    assert_eq!(value["action"], "submitted");
    assert_eq!(value["values"]["target"], "prod");
    assert_eq!(
        serde_json::from_value::<ExtensionUiResolveParams>(value).unwrap(),
        resolve
    );
    let cancelled: ExtensionUiResolveParams = serde_json::from_value(json!({
        "session_id": "session-1",
        "request_id": "req-1",
        "action": "cancelled"
    }))
    .unwrap();
    assert_eq!(cancelled.action, ExtensionUiAction::Cancelled);
    assert!(cancelled.values.is_empty());

    let result = ExtensionUiResolveResult {
        request_id: "req-1".into(),
        resolved: true,
    };
    assert_eq!(
        serde_json::to_value(&result).unwrap(),
        json!({"request_id": "req-1", "resolved": true})
    );
}

#[test]
fn node_wire_shapes_reject_unknown_fields() {
    assert!(
        serde_json::from_value::<UiDocument>(json!({
            "title": "x",
            "body": [],
            "extra": true
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<UiNode>(json!({
            "type": "text",
            "text": "hi",
            "extra": 1
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<UiNode>(json!({
            "type": "progress",
            "current": 1,
            "total": 2,
            "extra": 1
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<UiNode>(json!({
            "type": "unknown"
        }))
        .is_err()
    );
}

#[test]
fn valid_document_covers_all_node_variants() {
    let document = UiDocument {
        title: Some("All".into()),
        body: vec![
            UiNode::Text {
                text: "docs".into(),
                link: Some("https://example.com".into()),
            },
            UiNode::Text {
                text: "insecure".into(),
                link: Some("http://example.com/a".into()),
            },
            UiNode::Row {
                children: vec![text_node("left"), text_node("right")],
            },
            UiNode::List {
                items: vec![UiListItem {
                    label: "item".into(),
                    detail: Some("detail".into()),
                    link: Some("https://example.com/item".into()),
                }],
            },
            UiNode::Progress {
                label: Some("Progress".into()),
                current: 2,
                total: Some(5),
            },
            UiNode::Progress {
                label: None,
                current: 0,
                total: None,
            },
            UiNode::Input {
                id: "secret".into(),
                label: "Token".into(),
                placeholder: None,
                default: Some("x".into()),
                secret: true,
                multiline: true,
            },
        ],
        actions: Vec::new(),
    };
    validate_ui_document(&document).unwrap();
}

fn assert_invalid_document(document: &UiDocument, reason: &str) {
    let error = validate_ui_document(document).expect_err("document must be rejected");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.details.as_ref().unwrap()["reason"],
        json!(reason),
        "details: {:?}",
        error.details
    );
}

#[test]
fn rejects_invalid_links_and_ids_and_duplicates() {
    for link in [
        "ftp://example.com",
        "javascript:alert(1)",
        "https://",
        "http://",
        "https://exa mple.com",
        "example.com",
        "",
    ] {
        assert_invalid_document(
            &UiDocument {
                title: None,
                body: vec![UiNode::Text {
                    text: "x".into(),
                    link: Some(link.into()),
                }],
                actions: Vec::new(),
            },
            REASON_INVALID_UI_DOCUMENT,
        );
    }
    for id in ["", "1field", "has space", "a.b", "x/y", &"a".repeat(65)] {
        assert_invalid_document(
            &UiDocument {
                title: None,
                body: vec![UiNode::Confirm {
                    id: id.into(),
                    label: "ok?".into(),
                    default: None,
                }],
                actions: Vec::new(),
            },
            REASON_INVALID_UI_DOCUMENT,
        );
    }
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: vec![
                UiNode::Confirm {
                    id: "same".into(),
                    label: "one".into(),
                    default: None,
                },
                UiNode::Row {
                    children: vec![UiNode::Input {
                        id: "same".into(),
                        label: "two".into(),
                        placeholder: None,
                        default: None,
                        secret: false,
                        multiline: false,
                    }],
                },
            ],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );
}

#[test]
fn rejects_bounds_violations() {
    // Select defaults must exist in options and options are bounded.
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: vec![UiNode::Select {
                id: "s".into(),
                label: "pick".into(),
                options: vec!["a".into()],
                default: Some("b".into()),
            }],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: vec![UiNode::Select {
                id: "s".into(),
                label: "pick".into(),
                options: vec![],
                default: None,
            }],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );

    // Progress bounds.
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: vec![UiNode::Progress {
                label: None,
                current: 4,
                total: Some(3),
            }],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: vec![UiNode::Progress {
                label: None,
                current: 0,
                total: Some(0),
            }],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );

    // Text size and total serialized size.
    assert_invalid_document(
        &UiDocument {
            title: Some("x".repeat(MAX_UI_TEXT_BYTES + 1)),
            body: vec![],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );
    let big_body = (0..100)
        .map(|_| text_node(&"a".repeat(1000)))
        .collect::<Vec<_>>();
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: big_body,
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );

    // Node count.
    let too_many_nodes = (0..=MAX_UI_NODES)
        .map(|_| text_node("x"))
        .collect::<Vec<_>>();
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: too_many_nodes,
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );

    // Depth.
    let mut deep = text_node("leaf");
    for _ in 0..MAX_UI_DEPTH {
        deep = UiNode::Row {
            children: vec![deep],
        };
    }
    assert_invalid_document(
        &UiDocument {
            title: None,
            body: vec![deep],
            actions: Vec::new(),
        },
        REASON_INVALID_UI_DOCUMENT,
    );
}

#[test]
fn validates_response_values_as_bounded_scalars() {
    let ok = ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: BTreeMap::from([
            ("name".to_string(), json!("value")),
            ("confirm".to_string(), json!(true)),
            ("count".to_string(), json!(3)),
            ("unset".to_string(), json!(null)),
        ]),
        action_id: None,
    };
    validate_ui_response(&ok).unwrap();

    let mut nested = ok.clone();
    nested
        .values
        .insert("bad".to_string(), json!({"nested": true}));
    let error = validate_ui_response(&nested).expect_err("object value");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.details.as_ref().unwrap()["reason"],
        json!(REASON_INVALID_UI_VALUES)
    );

    let mut array = ok.clone();
    array.values.insert("bad".into(), json!([1, 2]));
    assert!(validate_ui_response(&array).is_err());

    let mut bad_key = ok.clone();
    bad_key.values.insert("bad key".into(), json!("x"));
    assert!(validate_ui_response(&bad_key).is_err());

    let mut huge = ok.clone();
    huge.values
        .insert("name".into(), json!("x".repeat(MAX_UI_VALUE_BYTES + 1)));
    assert!(validate_ui_response(&huge).is_err());

    let mut too_many = BTreeMap::new();
    for index in 0..=MAX_UI_VALUES {
        too_many.insert(format!("field{index}"), json!(1));
    }
    let error = validate_ui_values(&too_many).expect_err("too many values");
    assert_eq!(
        error.details.as_ref().unwrap()["reason"],
        json!(REASON_INVALID_UI_VALUES)
    );
}
