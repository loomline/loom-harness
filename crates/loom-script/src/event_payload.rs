//! Event payload helpers for scoped and nested execution scopes.

use loom_ext::ExecutionScope;
use serde_json::{Map, Value as JsonValue};

pub(crate) fn scope_json(scope: &ExecutionScope) -> JsonValue {
    serde_json::to_value(scope).unwrap_or(JsonValue::Null)
}

/// Flattens the object at `scope` into the top level when a key is absent.
pub(crate) fn flatten_event_scope(map: &mut Map<String, JsonValue>) {
    let Some(JsonValue::Object(scope)) = map.get("scope").cloned() else {
        return;
    };
    for (key, value) in scope {
        if !map.contains_key(&key) {
            map.insert(key, value);
        }
    }
}

/// Merges an explicit scope into an event payload: scope fields are copied to
/// absent top-level keys (event fields win) and `scope` is always set.
pub(crate) fn apply_scope_payload(map: &mut Map<String, JsonValue>, scope: &ExecutionScope) {
    let scope_value = scope_json(scope);
    if let Some(scope_map) = scope_value.as_object() {
        for (key, value) in scope_map {
            if !map.contains_key(key) {
                map.insert(key.clone(), value.clone());
            }
        }
    }
    map.insert("scope".to_string(), scope_value);
}
