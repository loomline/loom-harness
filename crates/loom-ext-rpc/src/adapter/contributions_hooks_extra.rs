//! Additional hook implementations and shared wire parsers for [`super::contributions_hooks::RpcAbiHook`].

use std::collections::BTreeSet;

use loom_core::{
    AgentInput, ContentBlock, ContextItem, ErrorKind, ErrorPhase, HookDispatchKind, HookEvent,
    HookPoint, InputClaimOutcome, InputClaimed, LoomError, Message, ModelSelectionAction,
    ModelSelectionContext, ReadonlyContext, RequestContext, ToolLoadout, TurnEndAction, Verdict,
};
use loom_ext::abi::wire::{WireModelSelectionAction, WireToolLoadoutPatch};
use serde_json::{Map, Value, json};

use crate::adapter::contributions_hooks::RpcAbiHook;

pub(crate) fn hook_invalid_request(hook_name: &str, message: impl Into<String>) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("RPC hook `{hook_name}` failed: {}", message.into()),
    )
    .with_phase(ErrorPhase::Hook)
}

pub(crate) fn hook_points_for_name(
    name: &str,
    allow_context_read: bool,
    allow_prompt_modify: bool,
) -> BTreeSet<HookPoint> {
    match name {
        "transform_input" => BTreeSet::from([HookPoint::InputTransform]),
        "claim_input" => BTreeSet::from([HookPoint::InputClaim]),
        "transform_context" => BTreeSet::from([HookPoint::ContextTransform]),
        "request_context" => BTreeSet::from([HookPoint::ContextInject]),
        "convert_to_llm" => BTreeSet::from([HookPoint::ModelConvert]),
        "before_provider_request" => BTreeSet::from([HookPoint::ModelRequest]),
        "after_provider_response" => BTreeSet::from([HookPoint::ModelResponse]),
        "before_tool_call" => BTreeSet::from([HookPoint::ToolBefore]),
        "after_tool_call" => BTreeSet::from([HookPoint::ToolAfter]),
        "on_turn_end" => BTreeSet::from([HookPoint::TurnEnd]),
        "before_settle" => BTreeSet::from([HookPoint::RunBeforeSettle]),
        "compact_before" => BTreeSet::from([HookPoint::CompactBefore]),
        "compact_summary" => BTreeSet::from([HookPoint::CompactSummary]),
        "tool_loadout" => BTreeSet::from([HookPoint::ToolLoadout]),
        "on_system_prompt" => BTreeSet::from([HookPoint::PromptAssemble]),
        "model_select" => BTreeSet::from([HookPoint::ModelSelect]),
        "thinking_select" => BTreeSet::from([HookPoint::ModelThinking]),
        "provider_headers" => BTreeSet::from([HookPoint::ModelHeaders]),
        "on_event" => {
            let mut points: BTreeSet<HookPoint> = HookPoint::ALL
                .iter()
                .copied()
                .filter(|p| matches!(p.dispatch_kind(), HookDispatchKind::Notify))
                .collect();
            if allow_context_read {
                points.insert(HookPoint::TurnEnd);
            }
            if allow_prompt_modify {
                points.insert(HookPoint::PromptAssemble);
            }
            points
        }
        _ => BTreeSet::new(),
    }
}

pub(crate) fn primary_hook_point_for_name(name: &str) -> Option<HookPoint> {
    if name == "on_event" {
        return None;
    }
    hook_points_for_name(name, true, true).into_iter().next()
}

pub(super) async fn call_transform_input(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    input: &mut AgentInput,
) -> Result<(), LoomError> {
    let single_text = match input.content.as_slice() {
        [ContentBlock::Text { text }] => Some(text.clone()),
        _ => None,
    };
    let payload = json!({
        "input": single_text,
        "content": input.content,
    });
    let value = hook
        .call_hook("transform_input", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(());
    }
    match value {
        Value::String(text) => {
            *input = AgentInput::text(text);
            Ok(())
        }
        Value::Object(map) => {
            if let Some(raw_content) = map.get("content") {
                let blocks: Vec<ContentBlock> = serde_json::from_value(raw_content.clone())
                    .map_err(|e| {
                        hook_invalid_request("transform_input", format!("invalid `content`: {e}"))
                    })?;
                *input = AgentInput::new(blocks);
                return Ok(());
            }
            if let Some(raw_input) = map.get("input") {
                match raw_input {
                    Value::String(text) => *input = AgentInput::text(text.clone()),
                    other => {
                        let blocks: Vec<ContentBlock> = serde_json::from_value(other.clone())
                            .map_err(|e| {
                                hook_invalid_request(
                                    "transform_input",
                                    format!("invalid `input`: {e}"),
                                )
                            })?;
                        *input = AgentInput::new(blocks);
                    }
                }
                return Ok(());
            }
            Err(hook_invalid_request(
                "transform_input",
                "expected string, `{ input }`, `{ content }`, or null",
            ))
        }
        other => Err(hook_invalid_request(
            "transform_input",
            format!("expected string, object, or null, got {other}"),
        )),
    }
}

pub(super) async fn call_claim_input(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    input: &AgentInput,
) -> Result<Option<InputClaimed>, LoomError> {
    let single_text = match input.content.as_slice() {
        [ContentBlock::Text { text }] => Some(text.clone()),
        _ => None,
    };
    let payload = json!({
        "input": single_text,
        "content": input.content,
    });
    let value = hook
        .call_hook("claim_input", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(None);
    }
    let outcome: InputClaimOutcome = serde_json::from_value(value).map_err(|e| {
        hook_invalid_request("claim_input", format!("invalid InputClaimOutcome: {e}"))
    })?;
    Ok(outcome.into_option())
}

pub(super) async fn call_request_context(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    context: &RequestContext<'_>,
) -> Result<Vec<ContextItem>, LoomError> {
    let payload = json!({
        "messages": context.messages,
        "system_prompt": context.system_prompt,
        "tools": context.tools,
        "params": context.params,
    });
    let value = hook
        .call_hook("request_context", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    let raw_items = if let Some(items) = value.get("items") {
        items.clone()
    } else {
        value
    };
    serde_json::from_value::<Vec<ContextItem>>(raw_items).map_err(|e| {
        hook_invalid_request("request_context", format!("invalid ContextItem list: {e}"))
    })
}

pub(super) async fn call_convert_to_llm(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    messages: &mut Vec<Message>,
) -> Result<(), LoomError> {
    let payload = json!({ "messages": &*messages });
    let value = hook
        .call_hook("convert_to_llm", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(());
    }
    let raw_messages = if let Some(msgs) = value.get("messages") {
        msgs.clone()
    } else {
        value
    };
    *messages = serde_json::from_value::<Vec<Message>>(raw_messages)
        .map_err(|e| hook_invalid_request("convert_to_llm", format!("invalid messages: {e}")))?;
    Ok(())
}

pub(super) async fn call_after_provider_response(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    message: &mut Message,
) -> Result<(), LoomError> {
    let payload = json!({ "message": &*message });
    let value = hook
        .call_hook("after_provider_response", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(());
    }
    let raw_msg = if let Some(msg) = value.get("message") {
        msg.clone()
    } else {
        value
    };
    *message = serde_json::from_value::<Message>(raw_msg).map_err(|e| {
        hook_invalid_request("after_provider_response", format!("invalid message: {e}"))
    })?;
    Ok(())
}

pub(super) async fn call_before_settle(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    continuation_active: bool,
) -> Result<Option<TurnEndAction>, LoomError> {
    let payload = json!({ "continuation_active": continuation_active });
    let value = hook
        .call_hook("before_settle", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() || matches!(&value, Value::Object(map) if map.is_empty()) {
        return Ok(None);
    }
    let action: TurnEndAction = serde_json::from_value(value).map_err(|e| {
        hook_invalid_request("before_settle", format!("invalid TurnEndAction: {e}"))
    })?;
    action
        .validate_before_settle()
        .map_err(|e| hook_invalid_request("before_settle", e))?;
    Ok(Some(action))
}

pub(super) async fn call_compact_before(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    messages: &[Message],
) -> Result<Verdict, LoomError> {
    let payload = json!({ "messages": messages });
    let value = hook
        .call_hook("compact_before", payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(Verdict::Continue);
    }
    serde_json::from_value::<Verdict>(value)
        .map_err(|e| hook_invalid_request("compact_before", format!("invalid Verdict: {e}")))
}

pub(super) async fn call_compact_summary(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    messages: &[Message],
) -> Result<Option<String>, LoomError> {
    let payload = json!({ "messages": messages });
    let value = hook
        .call_hook("compact_summary", payload, Some(ctx.cancel()), None)
        .await?;
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        Value::Object(map) => match map.get("summary") {
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(Value::Null) | None if map.is_empty() => Ok(None),
            _ => Err(hook_invalid_request(
                "compact_summary",
                "expected null, string, or `{ summary: string }`",
            )),
        },
        other => Err(hook_invalid_request(
            "compact_summary",
            format!("expected null, string, or object, got {other}"),
        )),
    }
}

pub(super) async fn call_model_selection(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    hook_name: &str,
    selection: &mut ModelSelectionContext,
) -> Result<ModelSelectionAction, LoomError> {
    let payload = json!({
        "provider": selection.provider,
        "model": selection.model,
        "params": selection.params,
        "thinking": selection.params.thinking,
        "trigger": selection.trigger,
    });
    let value = hook
        .call_hook(hook_name, payload, Some(ctx.cancel()), None)
        .await?;
    if value.is_null() {
        return Ok(ModelSelectionAction::Continue);
    }
    let wire: WireModelSelectionAction = serde_json::from_value(value).map_err(|e| {
        hook_invalid_request(hook_name, format!("invalid WireModelSelectionAction: {e}"))
    })?;
    let action = wire.into_action();
    if let ModelSelectionAction::Replace {
        ref provider,
        ref model,
        ref params,
    } = action
    {
        if let Some(p) = provider {
            if p.trim().is_empty() {
                return Err(hook_invalid_request(
                    hook_name,
                    "invalid `provider`: must not be empty",
                ));
            }
            selection.provider = p.trim().to_string();
        }
        if let Some(m) = model {
            if m.trim().is_empty() {
                return Err(hook_invalid_request(
                    hook_name,
                    "invalid `model`: must not be empty",
                ));
            }
            selection.model = m.trim().to_string();
        }
        if let Some(p) = params {
            selection.params = p.clone();
        }
    }
    Ok(action)
}

pub(super) async fn call_on_event(
    hook: &RpcAbiHook,
    ctx: &ReadonlyContext,
    event: &HookEvent,
) -> Result<(), LoomError> {
    let payload = serde_json::to_value(event).map_err(|error| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize hook event: {error}"),
        )
        .with_phase(ErrorPhase::Hook)
    })?;
    let _ = hook
        .call_hook("on_event", payload, Some(ctx.cancel()), None)
        .await?;
    Ok(())
}

pub(super) fn parse_wire_tool_loadout_patch(
    map: Map<String, Value>,
) -> Result<WireToolLoadoutPatch, LoomError> {
    let mut normalized = Map::new();
    for (key, value) in map {
        match key.as_str() {
            "allow_only" | "disable" | "enable" | "hide_declarations" | "description_overrides" => {
                normalized.insert(key, value);
            }
            "deny_namespace" | "deny_namespaces" => {
                merge_string_array(&mut normalized, "deny_namespace", value)?;
            }
            "activate_namespace" | "activate_namespaces" => {
                merge_string_array(&mut normalized, "activate_namespace", value)?;
            }
            other => {
                return Err(hook_invalid_request(
                    "tool_loadout",
                    format!("unknown tool_loadout action `{other}`"),
                ));
            }
        }
    }
    serde_json::from_value(Value::Object(normalized)).map_err(|e| {
        hook_invalid_request("tool_loadout", format!("invalid WireToolLoadoutPatch: {e}"))
    })
}

fn merge_string_array(
    target: &mut Map<String, Value>,
    canonical: &str,
    value: Value,
) -> Result<(), LoomError> {
    let Value::Array(items) = value else {
        return Err(hook_invalid_request(
            "tool_loadout",
            format!("invalid `{canonical}`: expected array of strings"),
        ));
    };
    let slot = target
        .entry(canonical.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(existing) = slot {
        existing.extend(items);
    }
    Ok(())
}

pub(super) fn apply_loadout_patch(
    value: Value,
    loadout: &mut ToolLoadout,
) -> Result<(), LoomError> {
    if value.is_null() {
        return Ok(());
    }
    let Value::Object(map) = value else {
        return Err(hook_invalid_request(
            "tool_loadout",
            "invalid tool_loadout response: expected JSON object",
        ));
    };
    let patch = parse_wire_tool_loadout_patch(map)?;
    patch.apply_to(loadout);
    Ok(())
}
