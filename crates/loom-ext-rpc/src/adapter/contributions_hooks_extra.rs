//! Additional hook implementations and shared wire parsers for [`super::contributions_hooks::RpcAbiHook`].

use loom_core::{
    AgentInput, ContentBlock, ContextItem, ErrorKind, ErrorPhase, HookEvent, InputClaimed,
    LoomError, Message, ModelSelectionAction, ModelSelectionContext, ReadonlyContext,
    RequestContext, ToolLoadout, TurnEndAction, Verdict,
};
use loom_ext::abi::wire::{
    apply_tool_loadout_value, decode_and_apply_model_selection, decode_before_settle_reply,
    decode_compact_summary_reply, decode_input_claim_reply, decode_verdict_reply,
};
use serde_json::{Value, json};

use crate::adapter::contributions_hooks::RpcAbiHook;

pub(crate) fn hook_invalid_request(hook_name: &str, message: impl Into<String>) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("RPC hook `{hook_name}` failed: {}", message.into()),
    )
    .with_phase(ErrorPhase::Hook)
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
    decode_input_claim_reply(value).map_err(|e| hook_invalid_request("claim_input", e))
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
    decode_before_settle_reply(value, false).map_err(|e| hook_invalid_request("before_settle", e))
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
    decode_verdict_reply(value).map_err(|e| hook_invalid_request("compact_before", e))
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
    decode_compact_summary_reply(value).map_err(|e| hook_invalid_request("compact_summary", e))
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
    decode_and_apply_model_selection(value, selection)
        .map_err(|e| hook_invalid_request(hook_name, e))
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

pub(super) fn apply_loadout_patch(
    value: Value,
    loadout: &mut ToolLoadout,
) -> Result<(), LoomError> {
    apply_tool_loadout_value(value, loadout, false)
        .map_err(|e| hook_invalid_request("tool_loadout", e))
}
