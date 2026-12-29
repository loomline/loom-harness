use std::collections::BTreeMap;

use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiResponse, MAX_UI_ACTIONS, MAX_UI_CODE_BYTES,
    MAX_UI_MULTI_SELECT_VALUES, MAX_UI_TEXT_BYTES, REASON_INVALID_UI_DOCUMENT,
    REASON_INVALID_UI_RESOURCE, REASON_INVALID_UI_VALUES, UiAction, UiActionStyle, UiCspPolicy,
    UiDescriptor, UiDocument, UiNode, UiRenderDescriptor, UiRenderKind, UiResourceDeclaration,
    UiResourceMessage, UiSlot, parse_ui_resource_uri, validate_ui_descriptor, validate_ui_document,
    validate_ui_render_descriptor, validate_ui_resource_declaration, validate_ui_resource_message,
    validate_ui_resource_message_for_extension, validate_ui_response,
    validate_ui_response_for_document, validate_ui_values, validate_ui_values_for_document,
};
use serde_json::{Value, json};

#[test]
fn extension_ids_allow_digits_underscore_hyphen_and_dots() {
    for ext in [
        "0ext",
        "123-demo",
        "_internal",
        "-leading-dash",
        "alpha_9",
        "custom.ext.id",
        "org.acme.panel-1",
    ] {
        let descriptor = UiDescriptor {
            extension: ext.to_string(),
            id: "status".to_string(),
            slot: UiSlot::Status,
            text: "ok".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: Vec::new(),
        };
        validate_ui_descriptor(&descriptor).unwrap_or_else(|err| panic!("{ext}: {err}"));

        let render = UiRenderDescriptor {
            extension: ext.to_string(),
            kind: UiRenderKind::Tool,
            custom_type: "card".to_string(),
            fallback_text: "fallback".to_string(),
            title: None,
            label: None,
            accent: None,
            structured_content: None,
            slots: None,
            group_key: None,
            group_label: None,
        };
        validate_ui_render_descriptor(&render).unwrap_or_else(|err| panic!("{ext}: {err}"));

        let uri = format!("ui://{ext}/panel/main");
        assert_eq!(parse_ui_resource_uri(&uri).unwrap(), (ext, "panel/main"));

        let resource = UiResourceDeclaration {
            uri,
            extension: ext.to_string(),
            title: None,
            fallback_text: "fallback".to_string(),
            structured_content: None,
            csp: UiCspPolicy::default(),
            permissions: Vec::new(),
        };
        validate_ui_resource_declaration(&resource).unwrap_or_else(|err| panic!("{ext}: {err}"));
    }

    for bad in [
        "",
        ".",
        "..",
        ".leading",
        "trailing.",
        "a..b",
        "ext:colon",
        "ext space",
    ] {
        let uri = format!("ui://{bad}/panel");
        let err = parse_ui_resource_uri(&uri).unwrap_err();
        assert_eq!(err.reason, REASON_INVALID_UI_RESOURCE, "ext={bad}");
    }
}

#[test]
fn document_actions_and_response_action_id_validation() {
    let doc = UiDocument {
        title: Some("Confirm Deploy".to_string()),
        body: vec![UiNode::Text {
            text: "Ship build 42?".to_string(),
            link: None,
        }],
        actions: vec![
            UiAction {
                id: "deploy".to_string(),
                label: "Deploy".to_string(),
                style: UiActionStyle::Primary,
            },
            UiAction {
                id: "abort".to_string(),
                label: "Abort".to_string(),
                style: UiActionStyle::Danger,
            },
        ],
    };
    validate_ui_document(&doc).unwrap();
    let encoded = serde_json::to_value(&doc).unwrap();
    let decoded: UiDocument = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, doc);

    // Deserializing legacy document without `actions` defaults to empty vec.
    let legacy: UiDocument = serde_json::from_value(json!({ "body": [] })).unwrap();
    assert!(legacy.actions.is_empty());

    // Deserializing response with and without `action_id`.
    let resp_legacy: ExtensionUiResponse =
        serde_json::from_value(json!({ "action": "submitted" })).unwrap();
    assert_eq!(resp_legacy.action_id, None);
    validate_ui_response(&resp_legacy).unwrap();

    let resp_ok = ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        action_id: Some("deploy".to_string()),
        values: BTreeMap::new(),
    };
    validate_ui_response(&resp_ok).unwrap();
    validate_ui_response_for_document(&doc, &resp_ok).unwrap();

    let resp_unknown = ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        action_id: Some("nonexistent".to_string()),
        values: BTreeMap::new(),
    };
    let err = validate_ui_response_for_document(&doc, &resp_unknown).unwrap_err();
    assert_eq!(err.reason, REASON_INVALID_UI_VALUES);
    assert_eq!(err.path.as_deref(), Some("action_id"));

    let resp_bad_syntax = ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        action_id: Some("1bad".to_string()),
        values: BTreeMap::new(),
    };
    assert_eq!(
        validate_ui_response(&resp_bad_syntax).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );

    // Duplicate action id, blank label, invalid id, and overflow rejected.
    let dup = UiDocument {
        title: None,
        body: Vec::new(),
        actions: vec![
            UiAction {
                id: "ok".to_string(),
                label: "First".to_string(),
                style: UiActionStyle::Default,
            },
            UiAction {
                id: "ok".to_string(),
                label: "Second".to_string(),
                style: UiActionStyle::Default,
            },
        ],
    };
    assert_eq!(
        validate_ui_document(&dup).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );

    let blank_label = UiDocument {
        title: None,
        body: Vec::new(),
        actions: vec![UiAction {
            id: "ok".to_string(),
            label: "   ".to_string(),
            style: UiActionStyle::Default,
        }],
    };
    assert_eq!(
        validate_ui_document(&blank_label).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );

    let too_many = UiDocument {
        title: None,
        body: Vec::new(),
        actions: (0..=MAX_UI_ACTIONS)
            .map(|i| UiAction {
                id: format!("a{i}"),
                label: format!("Action {i}"),
                style: UiActionStyle::Default,
            })
            .collect(),
    };
    assert_eq!(
        validate_ui_document(&too_many).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );
}

#[test]
fn multi_select_code_and_diff_validation() {
    let doc = UiDocument {
        title: Some("Review".to_string()),
        body: vec![
            UiNode::MultiSelect {
                id: "targets".to_string(),
                label: "Targets".to_string(),
                options: vec!["api".into(), "web".into(), "worker".into()],
                default: vec!["api".into(), "worker".into()],
            },
            UiNode::Code {
                language: Some("rust".to_string()),
                code: "fn main() {}\n".to_string(),
            },
            UiNode::Diff {
                path: Some("src/lib.rs".to_string()),
                diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n-old\n+new\n".to_string(),
            },
        ],
        actions: Vec::new(),
    };
    validate_ui_document(&doc).unwrap();
    let encoded = serde_json::to_value(&doc).unwrap();
    let decoded: UiDocument = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, doc);

    // Valid multi-select string array passes both standalone and document checks.
    let mut values = BTreeMap::new();
    values.insert("targets".to_string(), json!(["api", "web"]));
    validate_ui_values(&values).unwrap();
    validate_ui_values_for_document(&doc, &values).unwrap();

    // Unknown option rejected.
    let mut unknown = BTreeMap::new();
    unknown.insert("targets".to_string(), json!(["api", "mobile"]));
    assert_eq!(
        validate_ui_values_for_document(&doc, &unknown)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_VALUES
    );

    // Duplicate selection rejected.
    let mut dup_sel = BTreeMap::new();
    dup_sel.insert("targets".to_string(), json!(["api", "api"]));
    assert_eq!(
        validate_ui_values_for_document(&doc, &dup_sel)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_VALUES
    );

    // Array on non-multi_select key rejected by document validator.
    let mut wrong_key = BTreeMap::new();
    wrong_key.insert("other".to_string(), json!(["api"]));
    assert_eq!(
        validate_ui_values_for_document(&doc, &wrong_key)
            .unwrap_err()
            .reason,
        REASON_INVALID_UI_VALUES
    );

    // Non-string entries and oversized array rejected by standalone validator.
    let mut non_string = BTreeMap::new();
    non_string.insert("targets".to_string(), json!(["api", 3]));
    assert_eq!(
        validate_ui_values(&non_string).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );

    let too_many: Vec<Value> = (0..=MAX_UI_MULTI_SELECT_VALUES)
        .map(|i| json!(format!("o{i}")))
        .collect();
    let mut overflow = BTreeMap::new();
    overflow.insert("targets".to_string(), Value::Array(too_many));
    assert_eq!(
        validate_ui_values(&overflow).unwrap_err().reason,
        REASON_INVALID_UI_VALUES
    );

    // MultiSelect bad default (unknown or duplicate) rejected.
    for bad_default in [vec!["missing".to_string()], vec!["a".into(), "a".into()]] {
        let bad_doc = UiDocument {
            title: None,
            body: vec![UiNode::MultiSelect {
                id: "m".into(),
                label: "Pick".into(),
                options: vec!["a".into(), "b".into()],
                default: bad_default,
            }],
            actions: Vec::new(),
        };
        assert_eq!(
            validate_ui_document(&bad_doc).unwrap_err().reason,
            REASON_INVALID_UI_DOCUMENT
        );
    }

    // Code and Diff byte limits enforced.
    let big_code = UiDocument {
        title: None,
        body: vec![UiNode::Code {
            language: None,
            code: "x".repeat(MAX_UI_CODE_BYTES + 1),
        }],
        actions: Vec::new(),
    };
    assert_eq!(
        validate_ui_document(&big_code).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );

    let big_diff = UiDocument {
        title: None,
        body: vec![UiNode::Diff {
            path: Some("p".repeat(MAX_UI_TEXT_BYTES + 1)),
            diff: "+a\n".into(),
        }],
        actions: Vec::new(),
    };
    assert_eq!(
        validate_ui_document(&big_diff).unwrap_err().reason,
        REASON_INVALID_UI_DOCUMENT
    );
}

#[test]
fn resource_message_allows_owner_extension_and_rejects_cross_extension() {
    let own_req = UiResourceMessage::request(1, "ext/owner-ext/state/get", Some(json!({})));
    validate_ui_resource_message_for_extension("owner-ext", &own_req).unwrap();

    // Without owner context, ext/* must fail closed.
    assert_eq!(
        validate_ui_resource_message(&own_req).unwrap_err().reason,
        REASON_INVALID_UI_RESOURCE
    );

    // Cross-extension calls must be rejected.
    for method in [
        "ext/other-ext/state/get",
        "ext/owner-ext",
        "ext/owner-ext/",
        "ext/owner-ext//double",
        "ext//empty",
        "ext/owner-ext/bad method",
    ] {
        let msg = UiResourceMessage::request(2, method, None);
        let err = validate_ui_resource_message_for_extension("owner-ext", &msg).unwrap_err();
        assert_eq!(err.reason, REASON_INVALID_UI_RESOURCE, "method={method}");
        assert_eq!(err.path.as_deref(), Some("method"));
    }

    // Standard methods continue to pass with owner extension.
    validate_ui_resource_message_for_extension(
        "owner-ext",
        &UiResourceMessage::request(3, "ui/initialize", None),
    )
    .unwrap();
    validate_ui_resource_message_for_extension(
        "owner-ext",
        &UiResourceMessage::notification("ui/notifications/ready", None),
    )
    .unwrap();

    // Digit-leading and dotted owner extensions work too.
    validate_ui_resource_message_for_extension(
        "0-panel",
        &UiResourceMessage::request(4, "ext/0-panel/ping", None),
    )
    .unwrap();
    validate_ui_resource_message_for_extension(
        "custom.ext.id",
        &UiResourceMessage::request(5, "ext/custom.ext.id/state/get", Some(json!({}))),
    )
    .unwrap();
    assert_eq!(
        validate_ui_resource_message_for_extension(
            "custom.ext.id",
            &UiResourceMessage::request(6, "ext/other.ext.id/state/get", None),
        )
        .unwrap_err()
        .reason,
        REASON_INVALID_UI_RESOURCE
    );
}
