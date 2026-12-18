//! `request_context` transform hook: fail-closed context item injection.

use loom_core::{ContextItem, LoomError, RequestContext};
use serde_json::json;

use crate::bridge::parse_request_context_reply;
use crate::registrations::HookEvent;

use super::LuaHook;

pub(super) async fn request_context(
    hook: &LuaHook,
    context: &RequestContext<'_>,
) -> Result<Vec<ContextItem>, LoomError> {
    let mut items = Vec::new();
    let event = HookEvent::RequestContext;
    for reg in hook.hooks_for(event) {
        let messages = hook.serialize(reg, "messages", context.messages)?;
        let sections = hook.serialize(reg, "sections", &context.system_prompt.sections)?;
        let tools = hook.serialize(reg, "tools", context.tools)?;
        let params = hook.serialize(reg, "params", context.params)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "messages": messages,
            "system_prompt": {
                "sections": sections,
                "prompt": context.system_prompt.render(),
            },
            "tools": tools,
            "params": params,
        });
        let reply = hook.call(reg, event_json).await?;
        let extension_id = hook.context.extension_id().as_str();
        let parsed = parse_request_context_reply(reply, extension_id)
            .map_err(|error| hook.fail(reg, error))?;
        items.extend(parsed);
    }
    Ok(items)
}
