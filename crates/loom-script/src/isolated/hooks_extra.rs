//! Shared wire-format parsers and additional hook implementations for
//! [`super::hooks::IsolatedHook`].

use std::collections::BTreeSet;

use loom_core::{
    ErrorKind, ErrorPhase, HookDispatchKind, HookPoint, InputClaimOutcome, InputClaimed, LoomError,
    ModelSelectionAction, ToolLoadout, TurnEndAction, Verdict, validate_boundary_entries,
};
use loom_ext::abi::wire::{WireModelSelectionAction, WireToolLoadoutPatch};
use serde_json::{Map, Value as JsonValue};

use crate::convert::{LuaReply, json_type_name};
use crate::isolated::hooks::{IsolatedHook, IsolatedHookEntry};
use crate::isolated::lua_api::IsolatedHookKind;

pub(crate) fn hook_invalid_request(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    message: impl Into<String>,
) -> LoomError {
    let message = message.into();
    hook.vm()
        .record_error(format!("hook:{}: {message}", entry.event_name));
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("extension hook `{}` failed: {message}", entry.event_name),
    )
    .with_phase(ErrorPhase::Hook)
}

pub(crate) fn hook_points_for_kind(
    kind: IsolatedHookKind,
    allow_context_read: bool,
    allow_prompt_modify: bool,
) -> BTreeSet<HookPoint> {
    match kind {
        IsolatedHookKind::TransformInput => BTreeSet::from([HookPoint::InputTransform]),
        IsolatedHookKind::ClaimInput => BTreeSet::from([HookPoint::InputClaim]),
        IsolatedHookKind::TransformContext => BTreeSet::from([HookPoint::ContextTransform]),
        IsolatedHookKind::ConvertToLlm => BTreeSet::from([HookPoint::ModelConvert]),
        IsolatedHookKind::BeforeProviderRequest => BTreeSet::from([HookPoint::ModelRequest]),
        IsolatedHookKind::AfterProviderResponse => BTreeSet::from([HookPoint::ModelResponse]),
        IsolatedHookKind::BeforeToolCall => BTreeSet::from([HookPoint::ToolBefore]),
        IsolatedHookKind::AfterToolCall => BTreeSet::from([HookPoint::ToolAfter]),
        IsolatedHookKind::OnTurnEnd => BTreeSet::from([HookPoint::TurnEnd]),
        IsolatedHookKind::BeforeSettle => BTreeSet::from([HookPoint::RunBeforeSettle]),
        IsolatedHookKind::CompactBefore => BTreeSet::from([HookPoint::CompactBefore]),
        IsolatedHookKind::CompactSummary => BTreeSet::from([HookPoint::CompactSummary]),
        IsolatedHookKind::OnSystemPrompt => BTreeSet::from([HookPoint::PromptAssemble]),
        IsolatedHookKind::RequestContext => BTreeSet::from([HookPoint::ContextInject]),
        IsolatedHookKind::ToolLoadout => BTreeSet::from([HookPoint::ToolLoadout]),
        IsolatedHookKind::ModelSelect => BTreeSet::from([HookPoint::ModelSelect]),
        IsolatedHookKind::ThinkingSelect => BTreeSet::from([HookPoint::ModelThinking]),
        IsolatedHookKind::ProviderHeaders => BTreeSet::from([HookPoint::ModelHeaders]),
        IsolatedHookKind::OnEvent => {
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
    }
}

pub(crate) fn primary_hook_point(kind: IsolatedHookKind) -> Option<HookPoint> {
    match kind {
        IsolatedHookKind::OnEvent => None,
        other => hook_points_for_kind(other, true, true).into_iter().next(),
    }
}

pub(crate) fn parse_claim_input_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
) -> Result<Option<InputClaimed>, LoomError> {
    if reply.is_pass() {
        return Ok(None);
    }
    let LuaReply::Table(json) = reply else {
        return Err(hook_invalid_request(
            hook,
            entry,
            format!(
                "invalid InputClaimOutcome: expected table, nil, or false, got {}",
                reply.type_name()
            ),
        ));
    };
    let outcome: InputClaimOutcome = serde_json::from_value(json).map_err(|e| {
        hook_invalid_request(hook, entry, format!("invalid InputClaimOutcome: {e}"))
    })?;
    Ok(outcome.into_option())
}

pub(crate) fn parse_turn_end_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
) -> Result<Option<TurnEndAction>, LoomError> {
    if reply.is_pass() {
        return Ok(None);
    }
    let LuaReply::Table(mut json) = reply else {
        return Err(hook_invalid_request(
            hook,
            entry,
            format!(
                "invalid TurnEndAction: expected table, nil, or false, got {}",
                reply.type_name()
            ),
        ));
    };
    if let JsonValue::Object(map) = &mut json {
        if entry.kind == IsolatedHookKind::BeforeSettle && map.is_empty() {
            return Ok(None);
        }
        if matches!(map.get("items"), Some(JsonValue::Object(empty)) if empty.is_empty()) {
            map.insert("items".to_string(), JsonValue::Array(Vec::new()));
        }
        if matches!(map.get("entries"), Some(JsonValue::Object(empty)) if empty.is_empty()) {
            map.insert("entries".to_string(), JsonValue::Array(Vec::new()));
        }
    }
    let action: TurnEndAction = serde_json::from_value(json)
        .map_err(|e| hook_invalid_request(hook, entry, format!("invalid TurnEndAction: {e}")))?;
    if entry.kind == IsolatedHookKind::BeforeSettle {
        action
            .validate_before_settle()
            .map_err(|e| hook_invalid_request(hook, entry, e))?;
    } else if !action.entries.is_empty() {
        validate_boundary_entries(&action.entries)
            .map_err(|e| hook_invalid_request(hook, entry, e))?;
    }
    Ok(Some(action))
}

pub(crate) fn parse_compact_before_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
) -> Result<Verdict, LoomError> {
    if reply.is_pass() {
        return Ok(Verdict::Continue);
    }
    let LuaReply::Table(json) = reply else {
        return Err(hook_invalid_request(
            hook,
            entry,
            format!(
                "invalid Verdict: expected table, nil, or false, got {}",
                reply.type_name()
            ),
        ));
    };
    serde_json::from_value::<Verdict>(json)
        .map_err(|e| hook_invalid_request(hook, entry, format!("invalid Verdict: {e}")))
}

pub(crate) fn parse_compact_summary_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
) -> Result<Option<String>, LoomError> {
    match reply {
        LuaReply::Nil | LuaReply::Bool(false) => Ok(None),
        LuaReply::String(text) => Ok(Some(text)),
        LuaReply::Table(JsonValue::Object(map)) => match map.get("summary") {
            Some(JsonValue::String(text)) => Ok(Some(text.clone())),
            Some(JsonValue::Null) | None if map.is_empty() => Ok(None),
            Some(other) => Err(hook_invalid_request(
                hook,
                entry,
                format!(
                    "invalid compact_summary `summary`: expected string, got {}",
                    json_type_name(other)
                ),
            )),
            None => Err(hook_invalid_request(
                hook,
                entry,
                "invalid compact_summary reply: expected string or `{ summary = string }`",
            )),
        },
        other => Err(hook_invalid_request(
            hook,
            entry,
            format!(
                "invalid compact_summary reply: expected string, table, nil, or false, got {}",
                other.type_name()
            ),
        )),
    }
}

pub(crate) fn parse_wire_model_selection_action(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    json: JsonValue,
) -> Result<ModelSelectionAction, LoomError> {
    let wire: WireModelSelectionAction = serde_json::from_value(json).map_err(|e| {
        hook_invalid_request(
            hook,
            entry,
            format!("invalid WireModelSelectionAction: {e}"),
        )
    })?;
    Ok(wire.into_action())
}

pub(crate) fn apply_wire_tool_loadout_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    map: Map<String, JsonValue>,
    loadout: &mut ToolLoadout,
) -> Result<(), LoomError> {
    let mut normalized = Map::new();
    for (key, value) in map {
        // Empty Lua tables serialize as `{}`; normalize array fields to `[]`.
        let value = match value {
            JsonValue::Object(empty)
                if empty.is_empty() && key.as_str() != "description_overrides" =>
            {
                JsonValue::Array(Vec::new())
            }
            other => other,
        };
        match key.as_str() {
            "allow_only" | "disable" | "enable" | "hide_declarations" | "description_overrides" => {
                normalized.insert(key, value);
            }
            "deny_namespace" | "deny_namespaces" => {
                merge_string_array_field(hook, entry, &mut normalized, "deny_namespace", value)?;
            }
            "activate_namespace" | "activate_namespaces" => {
                merge_string_array_field(
                    hook,
                    entry,
                    &mut normalized,
                    "activate_namespace",
                    value,
                )?;
            }
            other => {
                return Err(hook_invalid_request(
                    hook,
                    entry,
                    format!("unknown tool_loadout action `{other}`"),
                ));
            }
        }
    }
    let patch: WireToolLoadoutPatch = serde_json::from_value(JsonValue::Object(normalized))
        .map_err(|e| {
            hook_invalid_request(hook, entry, format!("invalid WireToolLoadoutPatch: {e}"))
        })?;
    patch.apply_to(loadout);
    Ok(())
}

fn merge_string_array_field(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    target: &mut Map<String, JsonValue>,
    canonical: &str,
    value: JsonValue,
) -> Result<(), LoomError> {
    let JsonValue::Array(items) = value else {
        return Err(hook_invalid_request(
            hook,
            entry,
            format!("invalid `{canonical}`: expected array of strings"),
        ));
    };
    let slot = target
        .entry(canonical.to_string())
        .or_insert_with(|| JsonValue::Array(Vec::new()));
    if let JsonValue::Array(existing) = slot {
        existing.extend(items);
    }
    Ok(())
}
