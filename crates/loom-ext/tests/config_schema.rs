use loom_core::ErrorKind;
use loom_ext::{ExtensionManifest, parse_manifest_toml, validate_config};
use serde_json::{Value, json};

#[test]
fn manifest_config_schema_parses_and_validates_relative_path() {
    let manifest = parse_manifest_toml(
        r#"
name = "goal"
version = "1.0.0"
config_schema = "config.schema.json"
"#,
    )
    .unwrap();
    assert_eq!(
        manifest.config_schema.as_deref(),
        Some("config.schema.json")
    );

    let minimal = parse_manifest_toml("name = \"goal\"\nversion = \"1.0.0\"").unwrap();
    assert_eq!(minimal.config_schema, None);

    for bad in [
        "/abs/schema.json",
        "../escape.json",
        "dir/../../schema.json",
        "",
        "dir/",
        "C:\\schema.json",
    ] {
        let error = parse_manifest_toml(&format!(
            "name = \"goal\"\nversion = \"1.0.0\"\nconfig_schema = \"{bad}\""
        ))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "config_schema `{bad}`");
    }

    let mut manifest = ExtensionManifest {
        name: "goal".to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: "main.lua".to_string(),
        runtime: None,
        requires: Vec::new(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: Some("/absolute.json".to_string()),
        depends_on: Vec::new(),
        order: None,
    };
    assert_eq!(manifest.validate().unwrap_err().kind, ErrorKind::Config);
    manifest.config_schema = Some("config.schema.json".to_string());
    manifest.validate().unwrap();
}

#[test]
fn no_schema_accepts_only_empty_or_null_config() {
    validate_config(None, &Value::Null).unwrap();
    validate_config(None, &json!({})).unwrap();
    validate_config(Some(&json!({ "type": "object" })), &Value::Null).unwrap();
    validate_config(Some(&json!({ "type": "object" })), &json!({})).unwrap();

    let error = validate_config(None, &json!({ "budget": 10 })).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("budget"), "{}", error.message);

    // `enabled` is host-owned and must be stripped before validation.
    let error = validate_config(None, &json!({ "enabled": true })).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);

    let error = validate_config(None, &json!("not-an-object")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    let error = validate_config(None, &json!([])).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

#[test]
fn schema_validates_config_and_rejects_unknown_keys_by_default() {
    let schema = json!({
        "type": "object",
        "properties": {
            "budget": { "type": "integer", "minimum": 1 },
            "label": { "type": "string" }
        }
    });
    validate_config(Some(&schema), &json!({ "budget": 5 })).unwrap();
    validate_config(Some(&schema), &json!({ "budget": 5, "label": "x" })).unwrap();

    let unknown =
        validate_config(Some(&schema), &json!({ "budget": 5, "extra": true })).unwrap_err();
    assert_eq!(unknown.kind, ErrorKind::Config);
    assert!(
        unknown.message.contains("extra") || unknown.message.contains("invalid extension config"),
        "{}",
        unknown.message
    );

    let wrong_type = validate_config(Some(&schema), &json!({ "budget": "lots" })).unwrap_err();
    assert_eq!(wrong_type.kind, ErrorKind::Config);

    let out_of_range = validate_config(Some(&schema), &json!({ "budget": 0 })).unwrap_err();
    assert_eq!(out_of_range.kind, ErrorKind::Config);
}

#[test]
fn nested_object_schemas_reject_unknown_keys_by_default() {
    let schema = json!({
        "type": "object",
        "properties": {
            "verifier": {
                "type": "object",
                "properties": {
                    "retries": { "type": "integer" }
                }
            },
            "limits": {
                "properties": {
                    "turns": { "type": "integer" }
                }
            }
        }
    });
    validate_config(
        Some(&schema),
        &json!({ "verifier": { "retries": 2 }, "limits": { "turns": 3 } }),
    )
    .unwrap();

    let nested_unknown = validate_config(
        Some(&schema),
        &json!({ "verifier": { "retries": 2, "model": "x" } }),
    )
    .unwrap_err();
    assert_eq!(nested_unknown.kind, ErrorKind::Config);

    let inferred_object_unknown = validate_config(
        Some(&schema),
        &json!({ "limits": { "turns": 3, "extra": 1 } }),
    )
    .unwrap_err();
    assert_eq!(inferred_object_unknown.kind, ErrorKind::Config);
}

#[test]
fn explicit_additional_properties_is_preserved() {
    let schema = json!({
        "type": "object",
        "properties": {
            "open": {
                "type": "object",
                "additionalProperties": true,
                "properties": { "known": { "type": "string" } }
            },
            "closed": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "known": { "type": "string" } }
            },
            "typed": {
                "type": "object",
                "additionalProperties": { "type": "integer" }
            }
        },
        "additionalProperties": true
    });
    validate_config(
        Some(&schema),
        &json!({
            "open": { "known": "a", "anything": 42 },
            "closed": { "known": "b" },
            "typed": { "a": 1, "b": 2 },
            "top_extra": true
        }),
    )
    .unwrap();

    let closed_unknown = validate_config(
        Some(&schema),
        &json!({ "closed": { "known": "b", "extra": true } }),
    )
    .unwrap_err();
    assert_eq!(closed_unknown.kind, ErrorKind::Config);

    let typed_wrong = validate_config(
        Some(&schema),
        &json!({ "typed": { "a": "not-an-integer" } }),
    )
    .unwrap_err();
    assert_eq!(typed_wrong.kind, ErrorKind::Config);
}

#[test]
fn invalid_schema_or_config_is_a_config_error() {
    for schema in [
        json!("string"),
        json!(null),
        json!([]),
        json!({ "type": "string" }),
        json!({ "type": "object", "properties": 5 }),
        json!({ "type": "object", "properties": { "x": { "type": "nonsense" } } }),
    ] {
        let error = validate_config(Some(&schema), &json!({ "x": 1 })).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "schema {schema}");
    }

    let schema = json!({ "type": "object", "properties": { "x": { "type": "integer" } } });
    let error = validate_config(Some(&schema), &json!([])).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    let error = validate_config(Some(&schema), &json!({ "x": "bad" })).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

#[test]
fn ref_schemas_are_not_rewritten_with_additional_properties() {
    let schema = json!({
        "type": "object",
        "$defs": {
            "options": {
                "type": "object",
                "properties": { "name": { "type": "string" } }
            }
        },
        "properties": {
            "options": { "$ref": "#/$defs/options" }
        }
    });
    validate_config(Some(&schema), &json!({ "options": { "name": "ok" } })).unwrap();
    // The referenced object schema still rejects unknown keys by default.
    let error = validate_config(
        Some(&schema),
        &json!({ "options": { "name": "ok", "extra": 1 } }),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}
