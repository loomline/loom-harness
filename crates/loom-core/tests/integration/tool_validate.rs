use serde_json::{Value, json};

use loom_core::tool_validate::{coerce_tool_arguments, validate_tool_arguments};
use loom_core::{ErrorKind, LoomError};

fn read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string"},
            "limit": {"type": "integer"},
            "temperature": {"type": "number"},
            "recursive": {"type": "boolean"},
            "mode": {"type": "string", "enum": ["fast", "safe"]},
            "tags": {"type": "array", "items": {"type": "integer"}},
            "nested": {
                "type": "object",
                "properties": {"flag": {"type": "boolean"}},
                "additionalProperties": {"type": "integer"}
            },
            "maybe": {"type": ["string", "null"]}
        },
        "required": ["path"]
    })
}

fn validation_error(result: Result<Value, LoomError>) -> LoomError {
    result.expect_err("expected validation error")
}

#[test]
fn coercions_follow_schema_types_and_leave_strings_alone() {
    let schema = read_schema();
    let args = json!({
        "path": "file.txt",
        "limit": "42",
        "temperature": "3.5",
        "recursive": "true",
        "mode": "fast",
        "tags": ["1", "2"],
        "nested": {"flag": "false", "extra": "7"},
        "maybe": "keep"
    });
    let validated = validate_tool_arguments("read", &schema, args).unwrap();
    assert_eq!(
        validated,
        json!({
            "path": "file.txt",
            "limit": 42,
            "temperature": 3.5,
            "recursive": true,
            "mode": "fast",
            "tags": [1, 2],
            "nested": {"flag": false, "extra": 7},
            "maybe": "keep"
        })
    );

    // Schema type "string" is never reinterpreted.
    let args = json!({
        "path": "42",
        "maybe": "true"
    });
    let validated = validate_tool_arguments("read", &schema, args).unwrap();
    assert_eq!(validated, json!({"path": "42", "maybe": "true"}));
}

#[test]
fn integer_and_boolean_coercion_rejects_non_matching_strings() {
    let schema = read_schema();
    let error = validation_error(validate_tool_arguments(
        "read",
        &schema,
        json!({"path": "x", "limit": "12.5"}),
    ));
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error
            .message
            .starts_with("invalid arguments for tool `read`: "),
        "got {}",
        error.message
    );

    let error = validation_error(validate_tool_arguments(
        "read",
        &schema,
        json!({"path": "x", "recursive": "yes"}),
    ));
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    // Infinity/NaN spellings are not JSON numbers.
    let number_schema = json!({
        "type": "object",
        "properties": {"value": {"type": "number"}}
    });
    for bad in ["NaN", "Infinity", "1e9999"] {
        let result = validate_tool_arguments("number_tool", &number_schema, json!({"value": bad}));
        assert!(result.is_err(), "expected {bad} to be rejected");
    }
}

#[test]
fn missing_required_wrong_type_and_enum_errors_are_reported() {
    let schema = read_schema();

    let missing = validation_error(validate_tool_arguments("read", &schema, json!({})));
    assert_eq!(missing.kind, ErrorKind::InvalidRequest);
    assert!(
        missing
            .message
            .starts_with("invalid arguments for tool `read`: ")
    );
    assert!(
        missing.message.contains("path") || missing.message.contains("required"),
        "got {}",
        missing.message
    );

    let wrong = validation_error(validate_tool_arguments(
        "read",
        &schema,
        json!({"path": 17}),
    ));
    assert_eq!(wrong.kind, ErrorKind::InvalidRequest);

    let enum_error = validation_error(validate_tool_arguments(
        "read",
        &schema,
        json!({"path": "x", "mode": "unknown"}),
    ));
    assert_eq!(enum_error.kind, ErrorKind::InvalidRequest);
}

#[test]
fn local_refs_and_prefix_items_are_coerced_and_validated() {
    let schema = json!({
        "$defs": {
            "count": {"type": "integer"}
        },
        "type": "object",
        "properties": {
            "counts": {
                "type": "array",
                "prefixItems": [{"$ref": "#/$defs/count"}],
                "items": false
            },
            "single": {"$ref": "#/$defs/count"}
        },
        "required": ["single"]
    });
    let validated =
        validate_tool_arguments("counter", &schema, json!({"counts": ["3"], "single": "9"}))
            .unwrap();
    assert_eq!(validated, json!({"counts": [3], "single": 9}));

    let error = validation_error(validate_tool_arguments(
        "counter",
        &schema,
        json!({"single": "bad"}),
    ));
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
}

#[test]
fn malformed_schema_is_a_validation_error_not_a_panic() {
    for schema in [
        json!({"type": 123}),
        json!({"type": "not-a-type"}),
        json!({"properties": "nope"}),
        json!("not an object"),
        json!(null),
        json!({"$ref": "#/$defs/missing"}),
    ] {
        let result = validate_tool_arguments("weird", &schema, json!({"a": 1}));
        if let Err(error) = result {
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
            assert!(
                error
                    .message
                    .starts_with("invalid arguments for tool `weird`: "),
                "schema {schema} produced {error}"
            );
        }
    }
}

#[test]
fn coercion_does_not_panic_on_deep_or_cyclic_schemas() {
    let schema = json!({
        "$defs": {"loop": {"$ref": "#/$defs/loop"}},
        "$ref": "#/$defs/loop"
    });
    let value = json!({"a": ["1", {"b": "2"}]});
    assert_eq!(coerce_tool_arguments(&schema, value.clone()), value);
}

#[test]
fn external_refs_are_rejected_without_io() {
    let schema = json!({
        "type": "object",
        "properties": {"x": {"$ref": "https://example.invalid/schema.json"}}
    });
    let error = validate_tool_arguments("remote", &schema, json!({"x": 1})).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("external $ref"));
}

#[test]
fn local_ref_siblings_are_coerced_and_validated() {
    let schema = json!({
        "$defs": {"base": {"type": "object", "properties": {"a": {"type": "number"}}}},
        "$ref": "#/$defs/base",
        "properties": {"b": {"type": "number"}}
    });
    let validated =
        validate_tool_arguments("siblings", &schema, json!({"a": "1", "b": "2"})).unwrap();
    assert_eq!(validated, json!({"a": 1, "b": 2}));
}

#[test]
fn external_ref_strings_inside_data_keywords_are_not_schema_refs() {
    let schema = json!({
        "type": "object",
        "properties": {
            "doc": {
                "type": "object",
                "default": {"$ref": "https://example.invalid/spec.json"}
            }
        }
    });
    let validated = validate_tool_arguments("data", &schema, json!({"doc": {}})).unwrap();
    assert_eq!(validated, json!({"doc": {}}));
}
