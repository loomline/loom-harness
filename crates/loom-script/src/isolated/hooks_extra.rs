//! Shared wire-format parsers and additional hook implementations for
//! [`super::hooks::IsolatedHook`].

use std::collections::BTreeSet;

use loom_core::{
    ErrorKind, ErrorPhase, HookPoint, InputClaimed, LoomError, ModelSelectionAction,
    ModelSelectionContext, ToolLoadout, TurnEndAction, Verdict,
};
use loom_ext::abi::wire::{
    decode_and_apply_model_selection, decode_before_settle_reply, decode_compact_summary_reply,
    decode_input_claim_reply, decode_turn_end_reply, decode_verdict_reply, hook_points_for_name,
    parse_tool_loadout_patch, primary_hook_point_for_name,
};
use serde_json::{Map, Value as JsonValue};

use crate::convert::LuaReply;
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
    hook_points_for_name(
        kind.canonical_name(),
        allow_context_read,
        allow_prompt_modify,
    )
}

pub(crate) fn primary_hook_point(kind: IsolatedHookKind) -> Option<HookPoint> {
    primary_hook_point_for_name(kind.canonical_name())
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
    decode_input_claim_reply(json).map_err(|e| hook_invalid_request(hook, entry, e))
}

pub(crate) fn parse_turn_end_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
) -> Result<Option<TurnEndAction>, LoomError> {
    if reply.is_pass() {
        return Ok(None);
    }
    let LuaReply::Table(json) = reply else {
        return Err(hook_invalid_request(
            hook,
            entry,
            format!(
                "invalid TurnEndAction: expected table, nil, or false, got {}",
                reply.type_name()
            ),
        ));
    };
    let parsed = if entry.kind == IsolatedHookKind::BeforeSettle {
        decode_before_settle_reply(json, true)
    } else {
        decode_turn_end_reply(json, true)
    };
    parsed.map_err(|e| hook_invalid_request(hook, entry, e))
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
    decode_verdict_reply(json).map_err(|e| hook_invalid_request(hook, entry, e))
}

pub(crate) fn parse_compact_summary_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    reply: LuaReply,
) -> Result<Option<String>, LoomError> {
    let json = match reply {
        LuaReply::Nil | LuaReply::Bool(false) => return Ok(None),
        LuaReply::String(text) => JsonValue::String(text),
        LuaReply::Table(value) => value,
        other => {
            return Err(hook_invalid_request(
                hook,
                entry,
                format!(
                    "invalid compact_summary reply: expected string, table, nil, or false, got {}",
                    other.type_name()
                ),
            ));
        }
    };
    decode_compact_summary_reply(json).map_err(|e| hook_invalid_request(hook, entry, e))
}

pub(crate) fn apply_wire_model_selection_action(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    json: JsonValue,
    selection: &mut ModelSelectionContext,
) -> Result<ModelSelectionAction, LoomError> {
    decode_and_apply_model_selection(json, selection)
        .map_err(|e| hook_invalid_request(hook, entry, e))
}

pub(crate) fn apply_wire_tool_loadout_reply(
    hook: &IsolatedHook,
    entry: &IsolatedHookEntry,
    map: Map<String, JsonValue>,
    loadout: &mut ToolLoadout,
) -> Result<(), LoomError> {
    let patch =
        parse_tool_loadout_patch(map, true).map_err(|e| hook_invalid_request(hook, entry, e))?;
    patch.apply_to(loadout);
    Ok(())
}
