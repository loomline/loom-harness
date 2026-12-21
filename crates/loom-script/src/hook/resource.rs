//! Lua `resource_discovery` hook adapter.

use async_trait::async_trait;
use loom_core::LoomError;
use loom_resources::{
    DiscoveredResources, PromptContribution, ResourceDiscoveryContext, ResourceDiscoveryHook,
    ResourceFilterSet, SkillContribution, ThemeContribution,
};
use serde_json::{Map, Value as JsonValue};

use crate::actor::ActorHandle;
use crate::convert::LuaReply;
use loom_ext::ExtensionContext;

use crate::registrations::HookEvent;

use super::{HookRegistration, LuaHook};

/// Runs one extension's `resource_discovery` callbacks sequentially and
/// aggregates their contributions; later callbacks win inside the extension.
pub(crate) struct LuaResourceDiscoveryHook {
    pub(crate) actor: ActorHandle,
    pub(crate) context: ExtensionContext,
    pub(crate) hooks: Vec<HookRegistration>,
}

impl LuaResourceDiscoveryHook {
    fn as_lua_hook(&self) -> LuaHook {
        LuaHook {
            actor: self.actor.clone(),
            context: self.context.clone(),
            hooks: self.hooks.clone(),
        }
    }
}

#[async_trait]
impl ResourceDiscoveryHook for LuaResourceDiscoveryHook {
    async fn discover(
        &self,
        context: &ResourceDiscoveryContext,
        _filter: &ResourceFilterSet,
    ) -> Result<DiscoveredResources, LoomError> {
        let hook = self.as_lua_hook();
        let mut discovered = DiscoveredResources::default();
        for reg in hook.hooks_for(HookEvent::ResourceDiscovery) {
            let event_json = serde_json::json!({
                "type": reg.event_name,
                "event": reg.event_name,
                "workspace": context.workspace,
                "config_dir": context.config_dir,
                "project_trusted": context.project_trusted,
            });
            let reply = hook.call(reg, event_json).await?;
            let contribution = parse_reply(&hook, reg, reply)?;
            discovered.skills.extend(contribution.skills);
            discovered.templates.extend(contribution.templates);
            discovered.themes.extend(contribution.themes);
        }
        Ok(discovered)
    }
}

fn parse_reply(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
) -> Result<DiscoveredResources, LoomError> {
    if reply.is_pass() {
        return Ok(DiscoveredResources::default());
    }
    let json = match reply {
        LuaReply::Table(json) => json,
        other => return Err(hook.invalid_return(reg, "table or nil", &other)),
    };
    let Some(map) = json.as_object() else {
        return Err(hook.invalid_return(reg, "table or nil", &LuaReply::Table(json)));
    };
    let mut resources = DiscoveredResources::default();
    if let Some(skills) = array_field(hook, reg, map, "skills")? {
        for item in skills {
            let entry = table_field(hook, reg, &item, "skills entry")?;
            resources.skills.push(SkillContribution {
                name: required_string(hook, reg, entry, "name")?,
                description: optional_string(hook, reg, entry, "description")?.unwrap_or_default(),
                body: required_string(hook, reg, entry, "body")?,
            });
        }
    }
    if let Some(prompts) = array_field(hook, reg, map, "prompts")? {
        for item in prompts {
            let entry = table_field(hook, reg, &item, "prompts entry")?;
            resources.templates.push(PromptContribution {
                name: required_string(hook, reg, entry, "name")?,
                description: optional_string(hook, reg, entry, "description")?,
                body: required_string(hook, reg, entry, "body")?,
            });
        }
    }
    if let Some(themes) = array_field(hook, reg, map, "themes")? {
        for item in themes {
            let entry = table_field(hook, reg, &item, "themes entry")?;
            let data = entry
                .get("data")
                .cloned()
                .ok_or_else(|| hook.fail(reg, "invalid `themes` entry: missing `data`"))?;
            resources.themes.push(ThemeContribution {
                name: required_string(hook, reg, entry, "name")?,
                description: optional_string(hook, reg, entry, "description")?,
                data,
            });
        }
    }
    Ok(resources)
}

fn table_field<'a>(
    hook: &LuaHook,
    reg: &HookRegistration,
    value: &'a JsonValue,
    what: &str,
) -> Result<&'a Map<String, JsonValue>, LoomError> {
    value
        .as_object()
        .ok_or_else(|| hook.fail(reg, format!("invalid `{what}`: expected table")))
}

fn array_field(
    hook: &LuaHook,
    reg: &HookRegistration,
    map: &Map<String, JsonValue>,
    key: &str,
) -> Result<Option<Vec<JsonValue>>, LoomError> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Array(items)) => Ok(Some(items.clone())),
        Some(JsonValue::Object(empty)) if empty.is_empty() => Ok(Some(Vec::new())),
        Some(_) => Err(hook.fail(reg, format!("invalid `{key}`: expected array of tables"))),
    }
}

fn required_string(
    hook: &LuaHook,
    reg: &HookRegistration,
    map: &Map<String, JsonValue>,
    key: &str,
) -> Result<String, LoomError> {
    match map.get(key) {
        Some(JsonValue::String(value)) => Ok(value.clone()),
        Some(_) => Err(hook.fail(reg, format!("invalid `{key}`: expected string"))),
        None => Err(hook.fail(reg, format!("missing `{key}`"))),
    }
}

fn optional_string(
    hook: &LuaHook,
    reg: &HookRegistration,
    map: &Map<String, JsonValue>,
    key: &str,
) -> Result<Option<String>, LoomError> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(hook.fail(reg, format!("invalid `{key}`: expected string"))),
    }
}
