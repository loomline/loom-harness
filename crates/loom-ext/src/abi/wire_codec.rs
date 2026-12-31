//! Canonical hook-point mapping and JSON wire codecs shared by Lua and RPC adapters.
//!
//! Keeping hook-name resolution, payload encoding, and decision decoding here
//! ensures isolated Lua VMs and out-of-process JSON-RPC extensions enforce the
//! exact same validation and fail-closed semantics.

use std::collections::BTreeSet;

use loom_core::{
    ErrorKind, ErrorPhase, HookDispatchKind, HookPoint, InputClaimOutcome, InputClaimed, LoomError,
    ModelRequest, ModelSelectionAction, ModelSelectionContext, ToolLoadout, TurnEndAction, Verdict,
    validate_boundary_entries,
};
use serde_json::{Map, Value, json};

use crate::abi::wire::{
    ModelCallDecision, ToolCallDecision, WireModelSelectionAction, WireToolLoadoutPatch,
};

/// Canonical hook names shared by Lua and RPC runtimes (excluding `resource_discovery`).
pub const CANONICAL_HOOK_NAMES: &[&str] = &[
    "transform_input",
    "claim_input",
    "transform_context",
    "request_context",
    "convert_to_llm",
    "before_provider_request",
    "after_provider_response",
    "before_tool_call",
    "after_tool_call",
    "on_turn_end",
    "before_settle",
    "compact_before",
    "compact_summary",
    "tool_loadout",
    "on_system_prompt",
    "model_select",
    "thinking_select",
    "provider_headers",
    "on_event",
];

/// Resolves the [`HookPoint`] set authorized for a canonical hook name.
pub fn hook_points_for_name(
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

/// Returns the primary [`HookPoint`] for a canonical hook name, or `None` for
/// notify-only `"on_event"` and unknown names.
pub fn primary_hook_point_for_name(name: &str) -> Option<HookPoint> {
    if name == "on_event" {
        return None;
    }
    hook_points_for_name(name, true, true).into_iter().next()
}

/// Serializes a [`ModelRequest`] into the canonical wire payload object,
/// omitting `system` when absent so Lua and RPC see identical fields.
pub fn encode_model_request(request: &ModelRequest) -> Result<Value, serde_json::Error> {
    let mut map = Map::new();
    map.insert("model".to_string(), json!(request.model));
    if let Some(system) = &request.system {
        map.insert("system".to_string(), json!(system));
    }
    map.insert(
        "messages".to_string(),
        serde_json::to_value(&request.messages)?,
    );
    map.insert("tools".to_string(), serde_json::to_value(&request.tools)?);
    map.insert("params".to_string(), serde_json::to_value(&request.params)?);
    Ok(Value::Object(map))
}

/// Serializes a [`ToolLoadout`] snapshot into the canonical wire payload object.
pub fn encode_tool_loadout(loadout: &ToolLoadout) -> Value {
    let descriptors: Vec<Value> = loadout
        .descriptors()
        .iter()
        .map(|d| {
            let mut map = Map::new();
            map.insert("name".to_string(), json!(d.name));
            map.insert("description".to_string(), json!(d.description));
            if let Some(ns) = &d.namespace {
                map.insert("namespace".to_string(), json!(ns));
            }
            map.insert("exposure".to_string(), json!(d.exposure));
            map.insert("origin".to_string(), json!(d.origin.to_string()));
            map.insert("groups".to_string(), json!(d.groups));
            map.insert("default_active".to_string(), json!(d.default_active));
            map.insert("read_only".to_string(), json!(d.read_only));
            map.insert("annotations".to_string(), json!(d.annotations));
            Value::Object(map)
        })
        .collect();
    let groups: Vec<Value> = loadout
        .groups()
        .iter()
        .map(|g| {
            json!({
                "name": g.name,
                "description": g.description,
                "tools": g.tools,
                "default_active": g.default_active,
            })
        })
        .collect();
    json!({
        "descriptors": descriptors,
        "groups": groups,
        "active": loadout.active_tools(),
        "active_tools": loadout.active_tools(),
        "user_visible": loadout.user_visible_tools(),
        "ceiling": loadout.ceiling(),
        "denied": loadout.denied(),
        "enabled": loadout.enabled(),
        "hidden_declarations": loadout.hidden_declarations(),
        "description_overrides": loadout.description_overrides(),
    })
}

/// Decodes a `claim_input` wire response into an optional [`InputClaimed`].
pub fn decode_input_claim_reply(value: Value) -> Result<Option<InputClaimed>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let outcome: InputClaimOutcome =
        serde_json::from_value(value).map_err(|e| format!("invalid InputClaimOutcome: {e}"))?;
    Ok(outcome.into_option())
}

/// Decodes an `on_turn_end` wire response and validates any boundary entries.
pub fn decode_turn_end_reply(
    mut value: Value,
    normalize_empty_objects: bool,
) -> Result<Option<TurnEndAction>, String> {
    if value.is_null() {
        return Ok(None);
    }
    if normalize_empty_objects && let Value::Object(map) = &mut value {
        for key in ["items", "entries"] {
            if matches!(map.get(key), Some(Value::Object(empty)) if empty.is_empty()) {
                map.insert(key.to_string(), Value::Array(Vec::new()));
            }
        }
    }
    let action: TurnEndAction =
        serde_json::from_value(value).map_err(|e| format!("invalid TurnEndAction: {e}"))?;
    if !action.entries.is_empty() {
        validate_boundary_entries(&action.entries)?;
    }
    Ok(Some(action))
}

/// Decodes a `before_settle` wire response, treating `null` and `{}` as pass.
pub fn decode_before_settle_reply(
    mut value: Value,
    normalize_empty_objects: bool,
) -> Result<Option<TurnEndAction>, String> {
    if value.is_null() || matches!(&value, Value::Object(map) if map.is_empty()) {
        return Ok(None);
    }
    if normalize_empty_objects && let Value::Object(map) = &mut value {
        for key in ["items", "entries"] {
            if matches!(map.get(key), Some(Value::Object(empty)) if empty.is_empty()) {
                map.insert(key.to_string(), Value::Array(Vec::new()));
            }
        }
    }
    let action: TurnEndAction =
        serde_json::from_value(value).map_err(|e| format!("invalid TurnEndAction: {e}"))?;
    action.validate_before_settle()?;
    Ok(Some(action))
}

/// Decodes a `compact_before` wire response (`null` -> [`Verdict::Continue`]).
pub fn decode_verdict_reply(value: Value) -> Result<Verdict, String> {
    if value.is_null() {
        return Ok(Verdict::Continue);
    }
    serde_json::from_value::<Verdict>(value).map_err(|e| format!("invalid Verdict: {e}"))
}

/// Decodes a `compact_summary` wire response (`null`, `{}`, string, or `{ summary }`).
pub fn decode_compact_summary_reply(value: Value) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        Value::Object(map) => match map.get("summary") {
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(Value::Null) | None if map.is_empty() => Ok(None),
            Some(_) => Err("invalid compact_summary `summary`: expected string".to_string()),
            None => Err(
                "invalid compact_summary reply: expected null, string, or `{ summary: string }`"
                    .to_string(),
            ),
        },
        other => Err(format!(
            "invalid compact_summary reply: expected null, string, or object, got {other}"
        )),
    }
}

/// Decodes a [`WireModelSelectionAction`], validates non-empty trimmed
/// provider/model overrides, and applies `Replace` mutations to `selection`.
pub fn decode_and_apply_model_selection(
    value: Value,
    selection: &mut ModelSelectionContext,
) -> Result<ModelSelectionAction, String> {
    if value.is_null() {
        return Ok(ModelSelectionAction::Continue);
    }
    let wire: WireModelSelectionAction = serde_json::from_value(value)
        .map_err(|e| format!("invalid WireModelSelectionAction: {e}"))?;
    let action = wire.into_action();
    if let ModelSelectionAction::Replace {
        ref provider,
        ref model,
        ref params,
    } = action
    {
        if let Some(p) = provider {
            if p.trim().is_empty() {
                return Err("invalid `provider`: must not be empty".to_string());
            }
            selection.provider = p.trim().to_string();
        }
        if let Some(m) = model {
            if m.trim().is_empty() {
                return Err("invalid `model`: must not be empty".to_string());
            }
            selection.model = m.trim().to_string();
        }
        if let Some(p) = params {
            selection.params = p.clone();
        }
    }
    Ok(action)
}

/// Normalizes and parses a raw `tool_loadout` JSON object into a [`WireToolLoadoutPatch`].
///
/// Accepts plural aliases (`deny_namespaces`, `activate_namespaces`) and merges
/// them with the canonical singular keys while rejecting unknown actions.
pub fn parse_tool_loadout_patch(
    map: Map<String, Value>,
    normalize_empty_objects: bool,
) -> Result<WireToolLoadoutPatch, String> {
    let mut normalized = Map::new();
    for (key, value) in map {
        let value = match value {
            Value::Object(empty)
                if normalize_empty_objects
                    && empty.is_empty()
                    && key.as_str() != "description_overrides" =>
            {
                Value::Array(Vec::new())
            }
            other => other,
        };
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
            other => return Err(format!("unknown tool_loadout action `{other}`")),
        }
    }
    serde_json::from_value(Value::Object(normalized))
        .map_err(|e| format!("invalid WireToolLoadoutPatch: {e}"))
}

/// Parses a `tool_loadout` wire response (`null` or object) and applies it to `loadout`.
pub fn apply_tool_loadout_value(
    value: Value,
    loadout: &mut ToolLoadout,
    normalize_empty_objects: bool,
) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    let Value::Object(map) = value else {
        return Err("invalid tool_loadout response: expected JSON object".to_string());
    };
    let patch = parse_tool_loadout_patch(map, normalize_empty_objects)?;
    patch.apply_to(loadout);
    Ok(())
}

fn merge_string_array(
    target: &mut Map<String, Value>,
    canonical: &str,
    value: Value,
) -> Result<(), String> {
    let Value::Array(items) = value else {
        return Err(format!("invalid `{canonical}`: expected array of strings"));
    };
    let slot = target
        .entry(canonical.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(existing) = slot {
        existing.extend(items);
    }
    Ok(())
}

/// Decodes a request-phase [`ModelCallDecision`] and rejects response-phase variants.
pub fn decode_model_call_decision(
    value: Value,
    middleware_id: &str,
) -> Result<ModelCallDecision, LoomError> {
    let decision: ModelCallDecision = serde_json::from_value(value).map_err(|error| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid middleware `{middleware_id}` ModelCallDecision: {error}"),
        )
        .with_phase(ErrorPhase::Middleware)
    })?;
    if matches!(
        decision,
        ModelCallDecision::Accept | ModelCallDecision::Replace { .. }
    ) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "middleware `{middleware_id}` returned response-phase decision in request phase"
            ),
        )
        .with_phase(ErrorPhase::Middleware));
    }
    Ok(decision)
}

/// Decodes a pre-call [`ToolCallDecision`] and rejects forbidden argument/name rewrites.
pub fn decode_tool_call_decision(
    value: Value,
    middleware_id: &str,
) -> Result<ToolCallDecision, LoomError> {
    if let Some(obj) = value.as_object()
        && (obj.contains_key("arguments") || obj.contains_key("tool_name"))
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "middleware `{middleware_id}` cannot rewrite approved tool arguments; use tool.before hook"
            ),
        )
        .with_phase(ErrorPhase::Middleware));
    }
    serde_json::from_value(value).map_err(|error| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid tool_call middleware `{middleware_id}` decision: {error}"),
        )
        .with_phase(ErrorPhase::Middleware)
    })
}
