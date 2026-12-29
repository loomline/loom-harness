use serde_json::{Map, Value, json};

use super::{any, array, boolean, enum_strings, non_negative_integer, object, reference, string};

pub(super) fn add_definitions(defs: &mut Map<String, Value>) {
    let mut add = |name: &str, schema: Value| {
        defs.insert(name.to_string(), schema);
    };

    add(
        "UiAction",
        object(
            &["id", "label"],
            vec![
                ("id", string()),
                ("label", string()),
                ("style", enum_strings(&["default", "primary", "danger"])),
            ],
        ),
    );
    add(
        "ExtensionUiShowParams",
        object(
            &[
                "session_id",
                "request_id",
                "extension",
                "generation",
                "document",
            ],
            vec![
                ("session_id", string()),
                ("request_id", string()),
                ("extension", string()),
                ("generation", non_negative_integer()),
                (
                    "document",
                    object(
                        &["body"],
                        vec![
                            ("title", string()),
                            ("body", array(any())),
                            ("actions", array(reference("UiAction"))),
                        ],
                    ),
                ),
            ],
        ),
    );
    add(
        "ExtensionUiResolveParams",
        object(
            &["session_id", "request_id", "action"],
            vec![
                ("session_id", string()),
                ("request_id", string()),
                ("action", enum_strings(&["submitted", "cancelled"])),
                ("action_id", string()),
                ("values", json!({ "type": "object" })),
            ],
        ),
    );
    add(
        "ExtensionUiResourceMessageParams",
        object(
            &["session_id", "uri", "message"],
            vec![
                ("session_id", string()),
                ("uri", string()),
                ("message", json!({ "type": "object" })),
            ],
        ),
    );
    add(
        "ExtensionUiResourceMessageResult",
        object(
            &["delivered"],
            vec![
                ("delivered", boolean()),
                ("response", json!({ "type": "object" })),
            ],
        ),
    );
}
