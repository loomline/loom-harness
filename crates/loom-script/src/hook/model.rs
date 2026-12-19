//! Model/thinking selection and provider header hooks.

use loom_core::{
    LoomError, ModelParams, ModelSelectionAction, ModelSelectionContext, ProviderHeaderContext,
    ThinkingConfig,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::registrations::HookEvent;

use super::{HookRegistration, LuaHook};

fn selection_params(
    hook: &LuaHook,
    reg: &HookRegistration,
    selection: &ModelSelectionContext,
) -> Result<JsonValue, LoomError> {
    hook.serialize(reg, "params", &selection.params)
}

pub(super) async fn model_select(
    hook: &LuaHook,
    selection: &mut ModelSelectionContext,
) -> Result<(), LoomError> {
    run_selection(hook, HookEvent::ModelSelect, selection).await
}

pub(super) async fn thinking_select(
    hook: &LuaHook,
    selection: &mut ModelSelectionContext,
) -> Result<(), LoomError> {
    run_selection(hook, HookEvent::ThinkingSelect, selection).await
}

async fn run_selection(
    hook: &LuaHook,
    event: HookEvent,
    selection: &mut ModelSelectionContext,
) -> Result<(), LoomError> {
    for reg in hook.hooks_for(event) {
        let params = selection_params(hook, reg, selection)?;
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "event": reg.event_name.as_str(),
            "provider": selection.provider,
            "model": selection.model,
            "params": params,
            "thinking": selection.params.thinking,
            "trigger": selection.trigger,
        });
        let reply = hook.call(reg, event_json).await?;
        apply_reply(hook, reg, reply, selection)?;
    }
    Ok(())
}

fn apply_reply(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
    selection: &mut ModelSelectionContext,
) -> Result<(), LoomError> {
    if reply.is_pass() {
        return Ok(());
    }
    let json = match reply {
        LuaReply::Table(json) => json,
        LuaReply::String(text) if text.is_empty() || text == "continue" || text == "pass" => {
            return Ok(());
        }
        other => return Err(hook.invalid_return(reg, "table or nil", &other)),
    };
    let Some(map) = json.as_object() else {
        return Err(hook.invalid_return(reg, "table or nil", &LuaReply::Table(json)));
    };
    if let Some(action) = map.get("action").and_then(JsonValue::as_str) {
        match action.trim().to_ascii_lowercase().as_str() {
            "continue" | "pass" => return Ok(()),
            "reject" | "deny" => {
                let reason = map
                    .get("reason")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("rejected by extension")
                    .to_string();
                return Err(reject_error(&reason));
            }
            "replace" | "modify" => {}
            other => {
                return Err(hook.fail(
                    reg,
                    format!(
                        "invalid return from {} hook: unknown action `{other}`",
                        reg.event_name
                    ),
                ));
            }
        }
    }
    if let Some(reason) = map.get("reject") {
        let reason = match reason {
            JsonValue::String(text) => text.clone(),
            JsonValue::Bool(true) => map
                .get("reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("rejected by extension")
                .to_string(),
            other => {
                return Err(hook.fail(
                    reg,
                    format!(
                        "invalid `reject` value: expected string or true, got {}",
                        json_type_name(other)
                    ),
                ));
            }
        };
        return Err(reject_error(&reason));
    }
    if let Some(reason) = map.get("reason")
        && map.get("provider").is_none()
        && map.get("model").is_none()
        && map.get("params").is_none()
        && map.get("thinking").is_none()
        && map.get("action").is_none()
    {
        let _ = reason;
    }

    let provider = optional_string(hook, reg, map, "provider")?;
    let model = optional_string(hook, reg, map, "model")?;
    let mut params = match map.get("params") {
        None | Some(JsonValue::Null) => None,
        Some(value) => Some(parse_params(hook, reg, value.clone())?),
    };
    if let Some(thinking) = map.get("thinking").filter(|value| !value.is_null()) {
        let config = parse_thinking(hook, reg, thinking)?;
        let params = params.get_or_insert_with(|| selection.params.clone());
        params.thinking = Some(config);
    }
    if provider.is_none() && model.is_none() && params.is_none() {
        return Ok(());
    }
    apply_action(
        selection,
        ModelSelectionAction::Replace {
            provider,
            model,
            params,
        },
    );
    Ok(())
}

fn apply_action(selection: &mut ModelSelectionContext, action: ModelSelectionAction) {
    if let ModelSelectionAction::Replace {
        provider,
        model,
        params,
    } = action
    {
        if let Some(provider) = provider {
            selection.provider = provider;
        }
        if let Some(model) = model {
            selection.model = model;
        }
        if let Some(params) = params {
            selection.params = params;
        }
    }
}

fn reject_error(reason: &str) -> LoomError {
    LoomError::new(
        loom_core::ErrorKind::InvalidRequest,
        format!("model selection rejected: {reason}"),
    )
    .with_retryable(false)
    .with_phase(loom_core::ErrorPhase::Setup)
}

fn optional_string(
    hook: &LuaHook,
    reg: &HookRegistration,
    map: &Map<String, JsonValue>,
    key: &str,
) -> Result<Option<String>, LoomError> {
    match map.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(hook.fail(reg, format!("invalid `{key}` value: must not be empty")))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(other) => Err(hook.fail(
            reg,
            format!(
                "invalid `{key}` value: expected string, got {}",
                json_type_name(other)
            ),
        )),
    }
}

fn parse_params(
    hook: &LuaHook,
    reg: &HookRegistration,
    value: JsonValue,
) -> Result<ModelParams, LoomError> {
    serde_json::from_value::<ModelParams>(value)
        .map_err(|error| hook.fail(reg, format!("invalid `params` value: {error}")))
}

fn parse_thinking(
    hook: &LuaHook,
    reg: &HookRegistration,
    value: &JsonValue,
) -> Result<ThinkingConfig, LoomError> {
    match value {
        JsonValue::String(level) => ThinkingConfig::from_level(level).map_err(|error| {
            hook.fail(reg, format!("invalid `thinking` value: {}", error.message))
        }),
        JsonValue::Bool(false) => Ok(ThinkingConfig {
            enabled: false,
            budget_tokens: None,
        }),
        JsonValue::Bool(true) => Ok(ThinkingConfig {
            enabled: true,
            budget_tokens: None,
        }),
        JsonValue::Object(_) => serde_json::from_value::<ThinkingConfig>(value.clone())
            .map_err(|error| hook.fail(reg, format!("invalid `thinking` value: {error}"))),
        other => Err(hook.fail(
            reg,
            format!(
                "invalid `thinking` value: expected string, boolean, or table, got {}",
                json_type_name(other)
            ),
        )),
    }
}

pub(super) async fn provider_headers(
    hook: &LuaHook,
    context: &ProviderHeaderContext,
) -> Result<Vec<(String, String)>, LoomError> {
    let mut headers = Vec::new();
    for reg in hook.hooks_for(HookEvent::ProviderHeaders) {
        let event_json = json!({
            "type": reg.event_name.as_str(),
            "event": reg.event_name.as_str(),
            "provider": context.provider,
            "model": context.model,
        });
        let result = async {
            let reply = hook.call(reg, event_json).await?;
            parse_headers(hook, reg, reply, &mut headers)
        }
        .await;
        result.map_err(|error| {
            // Request construction fails closed; header hooks run as setup
            // work before any provider request can be sent.
            error
                .with_retryable(false)
                .with_phase(loom_core::ErrorPhase::Setup)
        })?;
    }
    Ok(headers)
}

fn parse_headers(
    hook: &LuaHook,
    reg: &HookRegistration,
    reply: LuaReply,
    out: &mut Vec<(String, String)>,
) -> Result<(), LoomError> {
    if reply.is_pass() {
        return Ok(());
    }
    let json = match reply {
        LuaReply::Table(json) => json,
        other => return Err(hook.invalid_return(reg, "table or nil", &other)),
    };
    match json {
        JsonValue::Object(map) => {
            for (name, value) in map {
                let value = match value {
                    JsonValue::String(value) => value,
                    other => {
                        return Err(hook.fail(
                            reg,
                            format!(
                                "invalid provider header `{name}`: value must be a string, got {}",
                                json_type_name(&other)
                            ),
                        ));
                    }
                };
                out.push((name, value));
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                let entry = item.as_object().ok_or_else(|| {
                    hook.fail(
                        reg,
                        "invalid provider headers: array entries must be tables",
                    )
                })?;
                let name = entry
                    .get("name")
                    .or_else(|| entry.get("key"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| {
                        hook.fail(
                            reg,
                            "invalid provider headers: each entry requires a string `name`",
                        )
                    })?;
                let value = entry
                    .get("value")
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| {
                        hook.fail(
                            reg,
                            format!("invalid provider header `{name}`: missing string `value`"),
                        )
                    })?;
                out.push((name.to_string(), value.to_string()));
            }
        }
        other => {
            return Err(hook.invalid_return(reg, "table or nil", &LuaReply::Table(other)));
        }
    }
    Ok(())
}
