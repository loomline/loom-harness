//! Full `loom_core::Hook` adapter backed by an isolated per-extension VM.

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ContentBlock, ContextItem, ContextTransform, ErrorKind,
    ErrorPhase, Hook, HookEvent, HookRegistration, InputClaimed, LoomError, Message, ModelRequest,
    ModelSelectionAction, ModelSelectionContext, PromptSection, ProviderHeaderContext,
    ReadonlyContext, RequestContext, ToolCallPayload, ToolGate, ToolLoadout, ToolResult,
    ToolResultAction, TurnEndAction, Verdict,
};
use loom_ext::abi::{AbiExecutionScope, CallLease};
use serde::Serialize;
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::LuaReply;
use crate::decision::{
    Decision, apply_modify_before_model, apply_sections_json, has_key, parse_decision,
    unsupported_decision,
};
use crate::isolated::hook_parse::{
    AfterToolOutcome, apply_before_tool_reply, apply_messages_reply, apply_model_selection_reply,
    apply_transform_input, loadout_event, parse_after_tool_reply, parse_message_json,
    parse_provider_headers, parse_request_context_reply, typed_tool_event,
};
use crate::isolated::hooks_extra::{
    apply_wire_tool_loadout_reply, hook_invalid_request, parse_claim_input_reply,
    parse_compact_before_reply, parse_compact_summary_reply, parse_turn_end_reply,
};
use crate::isolated::lua_api::IsolatedHookKind;
use crate::isolated::vm::IsolatedVm;

#[derive(Clone)]
pub(crate) struct IsolatedHookEntry {
    pub(crate) kind: IsolatedHookKind,
    pub(crate) event_name: String,
    pub(crate) callback_key: String,
    pub(crate) registration: HookRegistration,
}

pub(crate) struct IsolatedHook {
    vm: IsolatedVm,
    hooks: Vec<IsolatedHookEntry>,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedHook {
    pub(crate) fn new(
        vm: IsolatedVm,
        hooks: Vec<IsolatedHookEntry>,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            hooks,
            bound_scope,
            bound_lease,
        }
    }

    pub(crate) fn vm(&self) -> &IsolatedVm {
        &self.vm
    }

    fn resolve_scope(&self) -> AbiExecutionScope {
        self.bound_scope
            .clone()
            .unwrap_or_else(|| self.vm.current_scope())
    }

    fn hooks_for(&self, kind: IsolatedHookKind) -> impl Iterator<Item = &IsolatedHookEntry> {
        self.hooks.iter().filter(move |h| h.kind == kind)
    }

    pub(crate) fn fail(&self, entry: &IsolatedHookEntry, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.vm
            .record_error(format!("hook:{}: {message}", entry.event_name));
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `{}` failed: {message}", entry.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }

    pub(crate) fn invalid_return(
        &self,
        entry: &IsolatedHookEntry,
        expected: &str,
        reply: &LuaReply,
    ) -> LoomError {
        self.fail(
            entry,
            format!(
                "invalid return from {} hook: expected {expected}, got {}",
                entry.event_name,
                reply.type_name()
            ),
        )
    }

    fn serialize<T: Serialize + ?Sized>(
        &self,
        entry: &IsolatedHookEntry,
        what: &str,
        value: &T,
    ) -> Result<JsonValue, LoomError> {
        serde_json::to_value(value)
            .map_err(|e| self.fail(entry, format!("failed to serialize {what}: {e}")))
    }

    async fn call(
        &self,
        entry: &IsolatedHookEntry,
        payload: JsonValue,
        cancel: CancellationToken,
    ) -> Result<LuaReply, LoomError> {
        let is_cancelled = cancel.clone();
        self.vm
            .invoke_with_lease(
                entry.callback_key.clone(),
                payload,
                self.resolve_scope(),
                self.bound_lease.clone(),
                cancel,
            )
            .await
            .map_err(|msg| {
                if is_cancelled.is_cancelled() || msg == "extension callback cancelled" {
                    LoomError::cancel().with_phase(ErrorPhase::Hook)
                } else {
                    self.fail(entry, msg)
                }
            })
    }

    async fn run_model_selection(
        &self,
        ctx: &ReadonlyContext,
        kind: IsolatedHookKind,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        let mut last = ModelSelectionAction::Continue;
        for entry in self.hooks_for(kind) {
            let params = self.serialize(entry, "params", &selection.params)?;
            let payload = json!({
                "type": entry.event_name,
                "event": entry.event_name,
                "provider": selection.provider,
                "model": selection.model,
                "params": params,
                "thinking": selection.params.thinking,
                "trigger": selection.trigger,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            match apply_model_selection_reply(self, entry, reply, selection)? {
                ModelSelectionAction::Continue => {}
                ModelSelectionAction::Reject(reason) => {
                    return Ok(ModelSelectionAction::Reject(reason));
                }
                replace @ ModelSelectionAction::Replace { .. } => last = replace,
            }
        }
        Ok(last)
    }
}

#[async_trait]
impl Hook for IsolatedHook {
    async fn transform_input(
        &self,
        ctx: &ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::TransformInput) {
            let single_text = match input.content.as_slice() {
                [ContentBlock::Text { text }] => Some(text.clone()),
                _ => None,
            };
            let payload = match &single_text {
                Some(text) => json!({ "type": entry.event_name, "input": text }),
                None => json!({
                    "type": entry.event_name,
                    "content": self.serialize(entry, "input", &input.content)?,
                }),
            };
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if reply.is_pass() {
                continue;
            }
            apply_transform_input(self, entry, reply, single_text.is_some(), input)?;
        }
        Ok(())
    }

    async fn claim_input(
        &self,
        ctx: &ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::ClaimInput) {
            let single_text = match input.content.as_slice() {
                [ContentBlock::Text { text }] => Some(text.clone()),
                _ => None,
            };
            let payload = json!({
                "type": entry.event_name,
                "input": single_text,
                "content": self.serialize(entry, "input", &input.content)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if let Some(claimed) = parse_claim_input_reply(self, entry, reply)? {
                return Ok(Some(claimed));
            }
        }
        Ok(None)
    }

    async fn transform_context(
        &self,
        ctx: &ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::TransformContext) {
            let payload = json!({
                "type": entry.event_name,
                "messages": self.serialize(entry, "messages", &*context.messages)?,
                "system_prompt": {
                    "sections": self.serialize(entry, "sections", &context.system_prompt.sections)?,
                    "prompt": context.system_prompt.render(),
                },
                "tools": self.serialize(entry, "tools", context.tools)?,
                "params": self.serialize(entry, "params", context.params)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.invalid_return(entry, "table, nil, or false", &reply));
            };
            *context.messages = apply_messages_reply(self, entry, json)?;
        }
        Ok(())
    }

    async fn convert_to_llm(
        &self,
        ctx: &ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::ConvertToLlm) {
            let payload = json!({
                "type": entry.event_name,
                "messages": self.serialize(entry, "messages", &*messages)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.invalid_return(entry, "table, nil, or false", &reply));
            };
            *messages = apply_messages_reply(self, entry, json)?;
        }
        Ok(())
    }

    async fn before_provider_request(
        &self,
        ctx: &ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        let _ = ctx;
        for entry in self.hooks_for(IsolatedHookKind::BeforeProviderRequest) {
            let mut payload = Map::new();
            payload.insert("type".to_string(), json!(entry.event_name));
            payload.insert("model".to_string(), json!(request.model));
            if let Some(system) = &request.system {
                payload.insert("system".to_string(), json!(system));
            }
            payload.insert(
                "messages".to_string(),
                self.serialize(entry, "messages", &request.messages)?,
            );
            payload.insert(
                "tools".to_string(),
                self.serialize(entry, "tools", &request.tools)?,
            );
            payload.insert(
                "params".to_string(),
                self.serialize(entry, "params", &request.params)?,
            );
            let reply = self
                .call(
                    entry,
                    JsonValue::Object(payload),
                    request.attempt.cancel.clone(),
                )
                .await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(JsonValue::Object(map)) = reply else {
                return Err(self.invalid_return(entry, "object table, nil, or false", &reply));
            };
            if map.contains_key("action") {
                let verdict: Verdict =
                    serde_json::from_value(JsonValue::Object(map)).map_err(|e| {
                        hook_invalid_request(self, entry, format!("invalid Verdict: {e}"))
                    })?;
                match verdict {
                    Verdict::Continue => continue,
                    other => return Ok(other),
                }
            }
            if let Some(decision) =
                parse_decision(&map, &entry.event_name).map_err(|e| self.fail(entry, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Deny(reason) => return Ok(Verdict::Deny { reason }),
                    Decision::Ask(reason) => return Ok(Verdict::Ask { reason }),
                    Decision::Modify => {
                        let mut candidate = request.clone();
                        apply_modify_before_model(&map, &mut candidate)
                            .map_err(|e| self.fail(entry, e))?;
                        *request = candidate;
                        continue;
                    }
                }
            }
            if let Some(deny) = map.get("deny") {
                match deny {
                    JsonValue::Null | JsonValue::Bool(false) => {}
                    JsonValue::Bool(true) => {
                        return Ok(Verdict::Deny {
                            reason: "denied by extension".to_string(),
                        });
                    }
                    JsonValue::String(reason) => {
                        return Ok(Verdict::Deny {
                            reason: reason.clone(),
                        });
                    }
                    other => {
                        return Err(self.fail(
                            entry,
                            format!(
                                "invalid `deny` value: expected string or boolean, got {}",
                                crate::convert::json_type_name(other)
                            ),
                        ));
                    }
                }
            }
            let mut candidate = request.clone();
            apply_modify_before_model(&map, &mut candidate).map_err(|e| self.fail(entry, e))?;
            *request = candidate;
        }
        Ok(Verdict::Continue)
    }

    async fn after_provider_response(
        &self,
        ctx: &ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::AfterProviderResponse) {
            let payload = json!({
                "type": entry.event_name,
                "message": self.serialize(entry, "message", &*message)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.invalid_return(entry, "table or nil", &reply));
            };
            if let JsonValue::Object(map) = &json
                && let Some(decision) =
                    parse_decision(map, &entry.event_name).map_err(|e| self.fail(entry, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Modify => {
                        if has_key(map, "message") {
                            let val = map.get("message").cloned().unwrap_or(JsonValue::Null);
                            *message = parse_message_json(val)
                                .map_err(|e| self.fail(entry, format!("invalid `message`: {e}")))?;
                        }
                        continue;
                    }
                    Decision::Deny(_) | Decision::Ask(_) => {
                        unsupported_decision(&entry.event_name, decision)
                            .map_err(|e| self.fail(entry, e))?;
                        continue;
                    }
                }
            }
            *message = parse_message_json(json)
                .map_err(|e| self.fail(entry, format!("invalid message returned: {e}")))?;
        }
        Ok(())
    }

    async fn before_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        let mut rewritten = false;
        for entry in self.hooks_for(IsolatedHookKind::BeforeToolCall) {
            let payload = typed_tool_event(entry, call, None);
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            let mut tool_name = call.tool_name.clone();
            let mut arguments = call.arguments.clone();
            if let Some(decision) =
                apply_before_tool_reply(self, entry, reply, &mut tool_name, &mut arguments)?
            {
                match decision {
                    ToolGate::Allow => {}
                    ToolGate::Rewrite { arguments: next } => {
                        call.tool_name = tool_name;
                        call.arguments = next;
                        rewritten = true;
                        continue;
                    }
                    terminal => return Ok(terminal),
                }
            }
            if arguments != call.arguments || tool_name != call.tool_name {
                rewritten = true;
            }
            call.tool_name = tool_name;
            call.arguments = arguments;
        }
        if rewritten {
            Ok(ToolGate::Rewrite {
                arguments: call.arguments.clone(),
            })
        } else {
            Ok(ToolGate::Allow)
        }
    }

    async fn after_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        let mut replaced = false;
        for entry in self.hooks_for(IsolatedHookKind::AfterToolCall) {
            let result_json = self.serialize(entry, "result", &*result)?;
            let payload = typed_tool_event(entry, call, Some(result_json));
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            match parse_after_tool_reply(self, entry, result, reply)? {
                AfterToolOutcome::Continue => {}
                AfterToolOutcome::Replace(replacement) => {
                    *result = *replacement;
                    replaced = true;
                }
                AfterToolOutcome::Block(reason) => return Ok(ToolResultAction::Block { reason }),
            }
        }
        if replaced {
            Ok(ToolResultAction::Replace(result.clone()))
        } else {
            Ok(ToolResultAction::Continue)
        }
    }

    async fn on_turn_end(
        &self,
        ctx: &ReadonlyContext,
        turn: usize,
        continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        let mut combined = TurnEndAction::default();
        for entry in self.hooks_for(IsolatedHookKind::OnTurnEnd) {
            let payload = json!({
                "type": entry.event_name,
                "turn": turn,
                "continuation_active": continuation_active,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if let Some(action) = parse_turn_end_reply(self, entry, reply)? {
                combined.items.extend(action.items);
                combined.entries.extend(action.entries);
                if matches!(action.control, loom_core::TurnControl::ForceContinue) {
                    combined.control = loom_core::TurnControl::ForceContinue;
                    if action.reason.is_some() {
                        combined.reason = action.reason;
                    }
                }
            }
        }
        Ok(combined)
    }

    async fn before_settle(
        &self,
        ctx: &ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::BeforeSettle) {
            let payload = json!({
                "type": entry.event_name,
                "continuation_active": continuation_active,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if let Some(action) = parse_turn_end_reply(self, entry, reply)? {
                return Ok(Some(action));
            }
        }
        Ok(None)
    }

    async fn compact_before(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::CompactBefore) {
            let payload = json!({
                "type": entry.event_name,
                "messages": self.serialize(entry, "messages", messages)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            let verdict = parse_compact_before_reply(self, entry, reply)?;
            if !matches!(verdict, Verdict::Continue) {
                return Ok(verdict);
            }
        }
        Ok(Verdict::Continue)
    }

    async fn compact_summary(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::CompactSummary) {
            let payload = json!({
                "type": entry.event_name,
                "messages": self.serialize(entry, "messages", messages)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if let Some(summary) = parse_compact_summary_reply(self, entry, reply)? {
                return Ok(Some(summary));
            }
        }
        Ok(None)
    }

    async fn on_system_prompt(
        &self,
        ctx: &ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::OnSystemPrompt) {
            let payload = json!({
                "type": entry.event_name,
                "sections": self.serialize(entry, "sections", &*sections)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.invalid_return(entry, "table, nil, or false", &reply));
            };
            match json {
                JsonValue::Object(map) => {
                    if let Some(decision) =
                        parse_decision(&map, &entry.event_name).map_err(|e| self.fail(entry, e))?
                    {
                        match decision {
                            Decision::Continue => continue,
                            Decision::Modify => {
                                let Some(val) = map.get("sections").cloned() else {
                                    return Err(self.fail(
                                        entry,
                                        "`decision = \"modify\"` requires `sections`",
                                    ));
                                };
                                apply_sections_json(val, sections, "sections")
                                    .map_err(|e| self.fail(entry, e))?;
                                continue;
                            }
                            Decision::Deny(reason) => {
                                return Err(self.fail(
                                    entry,
                                    format!("prompt assembly cannot be denied: {reason}"),
                                ));
                            }
                            Decision::Ask(_) => {
                                return Err(
                                    self.fail(entry, "prompt assembly cannot ask for approval")
                                );
                            }
                        }
                    }
                    if has_key(&map, "sections") {
                        let val = map.get("sections").cloned().unwrap_or(JsonValue::Null);
                        apply_sections_json(val, sections, "sections")
                            .map_err(|e| self.fail(entry, e))?;
                    } else {
                        apply_sections_json(JsonValue::Object(map), sections, "sections")
                            .map_err(|e| self.fail(entry, e))?;
                    }
                }
                other => {
                    apply_sections_json(other, sections, "sections")
                        .map_err(|e| self.fail(entry, e))?;
                }
            }
        }
        Ok(())
    }

    async fn request_context(
        &self,
        ctx: &ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let mut items = Vec::new();
        for entry in self.hooks_for(IsolatedHookKind::RequestContext) {
            let payload = json!({
                "type": entry.event_name,
                "messages": self.serialize(entry, "messages", context.messages)?,
                "system_prompt": {
                    "sections": self.serialize(entry, "sections", &context.system_prompt.sections)?,
                    "prompt": context.system_prompt.render(),
                },
                "tools": self.serialize(entry, "tools", context.tools)?,
                "params": self.serialize(entry, "params", context.params)?,
            });
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            let parsed = parse_request_context_reply(reply, self.vm.extension_id())
                .map_err(|e| self.fail(entry, e))?;
            items.extend(parsed);
        }
        Ok(items)
    }

    async fn tool_loadout(
        &self,
        ctx: &ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::ToolLoadout) {
            let payload = loadout_event(entry, loadout);
            let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(JsonValue::Object(map)) = reply else {
                return Err(hook_invalid_request(
                    self,
                    entry,
                    format!(
                        "invalid tool_loadout return: expected table, nil, or false, got {}",
                        reply.type_name()
                    ),
                ));
            };
            apply_wire_tool_loadout_reply(self, entry, map, loadout)?;
        }
        Ok(())
    }

    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        let kind = if thinking {
            IsolatedHookKind::ThinkingSelect
        } else {
            IsolatedHookKind::ModelSelect
        };
        self.hooks_for(kind).next().is_some()
    }

    async fn model_select(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        self.run_model_selection(ctx, IsolatedHookKind::ModelSelect, selection)
            .await
    }

    async fn thinking_select(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        self.run_model_selection(ctx, IsolatedHookKind::ThinkingSelect, selection)
            .await
    }

    async fn provider_headers(
        &self,
        ctx: &ReadonlyContext,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        let mut headers = Vec::new();
        for entry in self.hooks_for(IsolatedHookKind::ProviderHeaders) {
            let payload = json!({
                "type": entry.event_name,
                "event": entry.event_name,
                "provider": context.provider,
                "model": context.model,
            });
            let result = async {
                let reply = self.call(entry, payload, ctx.cancel().clone()).await?;
                parse_provider_headers(self, entry, reply, &mut headers)
            }
            .await;
            result.map_err(|e| e.with_retryable(false).with_phase(ErrorPhase::Setup))?;
        }
        Ok(headers)
    }

    async fn on_event(&self, ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::OnEvent) {
            let payload = self.serialize(entry, "event", event)?;
            let _ = self.call(entry, payload, ctx.cancel().clone()).await?;
        }
        Ok(())
    }
}
