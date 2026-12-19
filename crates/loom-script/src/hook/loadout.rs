//! `tool_loadout` hooks: Lua callbacks inspect the turn loadout and return
//! narrowing/activation actions applied in deterministic order.

use loom_core::{LoomError, ToolLoadout};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::registrations::HookEvent;

use super::tool::{annotations_json, exposure_str};
use super::{HookRegistration, LuaHook};

fn loadout_event(reg: &HookRegistration, loadout: &ToolLoadout) -> JsonValue {
    let descriptors: Vec<JsonValue> = loadout
        .descriptors()
        .iter()
        .map(|descriptor| {
            let mut map = Map::new();
            map.insert("name".to_string(), json!(descriptor.name));
            map.insert("description".to_string(), json!(descriptor.description));
            if let Some(namespace) = &descriptor.namespace {
                map.insert("namespace".to_string(), json!(namespace));
            }
            map.insert(
                "exposure".to_string(),
                json!(exposure_str(descriptor.exposure)),
            );
            map.insert("origin".to_string(), json!(descriptor.origin.to_string()));
            map.insert("groups".to_string(), json!(descriptor.groups));
            map.insert(
                "default_active".to_string(),
                json!(descriptor.default_active),
            );
            map.insert("read_only".to_string(), json!(descriptor.read_only));
            map.insert(
                "annotations".to_string(),
                annotations_json(&descriptor.annotations),
            );
            JsonValue::Object(map)
        })
        .collect();
    let groups: Vec<JsonValue> = loadout
        .groups()
        .iter()
        .map(|group| {
            json!({
                "name": group.name,
                "description": group.description,
                "tools": group.tools,
                "default_active": group.default_active,
            })
        })
        .collect();
    json!({
        "type": reg.event_name.as_str(),
        "descriptors": descriptors,
        "active": loadout.active_tools(),
        "user_visible": loadout.user_visible_tools(),
        "ceiling": loadout.ceiling().iter().cloned().collect::<Vec<_>>(),
        "groups": groups,
    })
}

fn parse_action_list(
    map: &Map<String, JsonValue>,
    key: &str,
    event_name: &str,
) -> Result<Option<Vec<String>>, String> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(empty)) if empty.is_empty() => Ok(Some(Vec::new())),
        Some(JsonValue::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                match item {
                    JsonValue::String(value) => values.push(value.clone()),
                    other => {
                        return Err(format!(
                            "invalid `{key}[{index}]` value: expected string, got {}",
                            json_type_name(other)
                        ));
                    }
                }
            }
            Ok(Some(values))
        }
        Some(other) => Err(format!(
            "invalid `{key}` value in {event_name} hook: expected array of strings, got {}",
            json_type_name(other)
        )),
    }
}

fn parse_actions(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
) -> Result<Option<LoadoutActions>, LoomError> {
    if reply.is_pass() {
        return Ok(None);
    }
    let json = match reply {
        LuaReply::Table(json) => json,
        other => {
            return Err(hook.invalid_return(reg, "table, nil, or false", &other));
        }
    };
    let JsonValue::Object(map) = &json else {
        return Err(hook.invalid_return(reg, "table, nil, or false", &LuaReply::Table(json)));
    };
    for key in map.keys() {
        if !matches!(
            key.as_str(),
            "allow_only" | "disable" | "enable" | "deny_namespaces" | "activate_namespaces"
        ) {
            return Err(hook.fail(reg, format!("unknown tool_loadout action `{key}`")));
        }
    }
    let fail = |message: String| hook.fail(reg, message);
    Ok(Some(LoadoutActions {
        allow_only: parse_action_list(map, "allow_only", &reg.event_name).map_err(fail)?,
        disable: parse_action_list(map, "disable", &reg.event_name).map_err(fail)?,
        deny_namespaces: parse_action_list(map, "deny_namespaces", &reg.event_name)
            .map_err(fail)?,
        enable: parse_action_list(map, "enable", &reg.event_name).map_err(fail)?,
        activate_namespaces: parse_action_list(map, "activate_namespaces", &reg.event_name)
            .map_err(fail)?,
    }))
}

struct LoadoutActions {
    allow_only: Option<Vec<String>>,
    disable: Option<Vec<String>>,
    deny_namespaces: Option<Vec<String>>,
    enable: Option<Vec<String>>,
    activate_namespaces: Option<Vec<String>>,
}

impl LoadoutActions {
    fn apply(self, loadout: &mut ToolLoadout) {
        if let Some(names) = self.allow_only {
            loadout.allow_only(names);
        }
        if let Some(names) = self.disable {
            for name in names {
                loadout.disable(&name);
            }
        }
        if let Some(namespaces) = self.deny_namespaces {
            for namespace in namespaces {
                loadout.deny_namespace(&namespace);
            }
        }
        if let Some(names) = self.enable {
            for name in names {
                loadout.enable(&name);
            }
        }
        if let Some(namespaces) = self.activate_namespaces {
            for namespace in namespaces {
                loadout.activate_namespace(&namespace);
            }
        }
    }
}

pub(super) async fn tool_loadout(
    hook: &LuaHook,
    loadout: &mut ToolLoadout,
) -> Result<(), LoomError> {
    let event = HookEvent::ToolLoadout;
    for reg in hook.hooks_for(event) {
        let event_json = loadout_event(reg, loadout);
        let reply = hook.call(reg, event_json).await?;
        if let Some(actions) = parse_actions(hook, reg, reply)? {
            actions.apply(loadout);
        }
    }
    Ok(())
}
