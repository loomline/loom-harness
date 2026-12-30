//! Deterministic JSON Schema description of the app-server wire contracts.
//!
//! The schema is hand-built from the crate's public constants and wire structs
//! so it needs no derive or reflection dependency. `docs/protocol/schema.json`
//! is generated from [`protocol_schema_json`] and checked by a test.

use serde_json::{Map, Value, json};

use crate::methods;
use crate::params::{EXTENSION_API_VERSION, PROTOCOL_VERSION};
use crate::results::SNAPSHOT_MESSAGE_LIMIT;

mod board_defs;
mod core_defs;
mod event_defs;
mod session_defs;
mod task_defs;
mod ui_defs;

fn string() -> Value {
    json!({ "type": "string" })
}

fn integer() -> Value {
    json!({ "type": "integer" })
}

fn non_negative_integer() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn number() -> Value {
    json!({ "type": "number" })
}

fn boolean() -> Value {
    json!({ "type": "boolean" })
}

fn any() -> Value {
    json!({})
}

fn array(items: Value) -> Value {
    json!({ "type": "array", "items": items })
}

fn enum_strings(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

fn literal(value: &str) -> Value {
    json!({ "const": value })
}

fn reference(name: &str) -> Value {
    json!({ "$ref": format!("#/definitions/{name}") })
}

fn object(required: &[&str], properties: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (name, schema) in properties {
        map.insert(name.to_string(), schema);
    }
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
    schema.insert("properties".to_string(), Value::Object(map));
    Value::Object(schema)
}

fn tagged_variant(
    tag_key: &str,
    tag_value: &str,
    required: &[&str],
    properties: Vec<(&str, Value)>,
) -> Value {
    let mut all_required = vec![tag_key];
    all_required.extend_from_slice(required);
    let mut all_properties = vec![(tag_key, literal(tag_value))];
    all_properties.extend(properties);
    object(&all_required, all_properties)
}

fn event_variant(name: &str, required: &[&str], properties: Vec<(&str, Value)>) -> Value {
    tagged_variant("type", name, required, properties)
}

fn one_of(variants: Vec<Value>) -> Value {
    json!({ "oneOf": variants })
}

fn error_kinds() -> Value {
    enum_strings(&[
        "auth",
        "permission",
        "invalid_request",
        "not_found",
        "rate_limit",
        "quota_exhausted",
        "upstream",
        "network",
        "timeout",
        "context_overflow",
        "unsupported_media",
        "tool_error",
        "tool_timeout",
        "tool_unavailable",
        "compaction_thrashing",
        "policy_unavailable",
        "content_filtered",
        "approval_timeout",
        "user_rejected",
        "suspension_expired",
        "budget_exhausted",
        "cancelled",
        "conflict",
        "config",
        "session",
        "internal",
    ])
}

fn error_phases() -> Value {
    enum_strings(&[
        "setup",
        "transport",
        "stream",
        "tool",
        "hook",
        "middleware",
        "compaction",
        "policy",
        "budget",
        "session",
        "protocol",
        "unknown",
    ])
}

fn definitions() -> Value {
    let mut defs = Map::new();
    board_defs::add_definitions(&mut defs);
    core_defs::add_definitions(&mut defs);
    session_defs::add_definitions(&mut defs);
    event_defs::add_definitions(&mut defs);
    task_defs::add_definitions(&mut defs);
    ui_defs::add_definitions(&mut defs);
    Value::Object(defs)
}

/// Deterministic JSON Schema document describing the app-server protocol.
///
/// Top-level `protocol_version`, `extension_api_version`, `methods`,
/// `notifications`, and `snapshot_message_limit` mirror the Rust constants;
/// `definitions` holds reusable schemas for envelopes, handshake payloads,
/// snapshots, session events, UI descriptors, and errors.
pub fn protocol_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://loom.dev/protocol/schema/1.json",
        "title": "loom app-server protocol",
        "description": "Wire envelope, handshake, snapshot, session event, extension UI descriptor, and error schemas for the loom app-server protocol version 1.",
        "protocol_version": PROTOCOL_VERSION,
        "extension_api_version": EXTENSION_API_VERSION,
        "snapshot_message_limit": SNAPSHOT_MESSAGE_LIMIT,
        "methods": methods::ALL,
        "notifications": [
            methods::SESSION_EVENT,
            methods::EXTENSION_UI_SHOW,
            methods::EXTENSION_UI_UPDATE,
            methods::EXTENSION_UI_CLOSE,
            methods::EXTENSION_UI_RESOURCE_MESSAGE,
        ],
        "definitions": definitions(),
    })
}

/// Pretty-printed [`protocol_schema`] with a trailing newline, suitable for
/// committing as `docs/protocol/schema.json`.
pub fn protocol_schema_json() -> String {
    let mut output = serde_json::to_string_pretty(&protocol_schema())
        .expect("protocol schema value is always serializable");
    output.push('\n');
    output
}
