use serde_json::json;

use loom_core::ErrorKind;
use loom_core::tool_validate::validate_tool_arguments;

fn union_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "value": {"type": ["number", "boolean"]}
        },
        "required": ["value"]
    })
}

#[test]
fn union_number_boolean_coerces_case_insensitive_booleans() {
    let schema = union_schema();
    for (input, expected) in [
        ("TRUE", json!(true)),
        ("True", json!(true)),
        ("FALSE", json!(false)),
        ("false", json!(false)),
        ("3.5", json!(3.5)),
        ("-2", json!(-2)),
    ] {
        let validated = validate_tool_arguments("union", &schema, json!({"value": input})).unwrap();
        assert_eq!(validated, json!({"value": expected}), "input {input}");
    }
}

#[test]
fn union_number_boolean_rejects_non_matching_strings() {
    let schema = union_schema();
    let error = validate_tool_arguments("union", &schema, json!({"value": "yes"}))
        .expect_err("yes is neither number nor boolean");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}
