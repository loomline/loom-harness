//! Full `loom_core::Hook` adapter backed by an isolated per-extension VM.

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, ContentBlock, ContextItem, ContextTransform, ErrorKind,
    ErrorPhase, Hook, HookDecision, LoomError, Message, ModelRequest, ModelSelectionAction,
    ModelSelectionContext, PromptSection, ProviderHeaderContext, RequestContext, ToolCallContext,
    ToolCallPayload, ToolLoadout, ToolResult, ToolResultAction,
};
use loom_ext::abi::AbiExecutionScope;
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
    parse_provider_headers, parse_request_context_reply, parse_string_list_field, typed_tool_event,
};
use crate::isolated::lua_api::IsolatedHookKind;
use crate::isolated::vm::IsolatedVm;

pub(crate) use crate::isolated::hook_parse::apply_tool_rewrite;

#[derive(Clone)]
pub(crate) struct IsolatedHookEntry {
    pub(crate) kind: IsolatedHookKind,
    pub(crate) event_name: String,
    pub(crate) callback_key: String,
}

pub(crate) struct IsolatedHook {
    vm: IsolatedVm,
    hooks: Vec<IsolatedHookEntry>,
    bound_scope: Option<AbiExecutionScope>,
}

impl IsolatedHook {
    pub(crate) fn new(
        vm: IsolatedVm,
        hooks: Vec<IsolatedHookEntry>,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            vm,
            hooks,
            bound_scope,
        }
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
        self.vm
            .invoke(
                entry.callback_key.clone(),
                payload,
                self.resolve_scope(),
                cancel,
            )
            .await
            .map_err(|msg| self.fail(entry, msg))
    }

    async fn run_model_selection(
        &self,
        kind: IsolatedHookKind,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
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
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
            apply_model_selection_reply(self, entry, reply, selection)?;
        }
        Ok(())
    }
}

#[async_trait]
impl Hook for IsolatedHook {
    async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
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
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
            if reply.is_pass() {
                continue;
            }
            apply_transform_input(self, entry, reply, single_text.is_some(), input)?;
        }
        Ok(())
    }

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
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
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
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

    async fn convert_to_llm(&self, messages: &mut Vec<Message>) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::ConvertToLlm) {
            let payload = json!({
                "type": entry.event_name,
                "messages": self.serialize(entry, "messages", &*messages)?,
            });
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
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
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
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
                .call(entry, JsonValue::Object(payload), CancellationToken::new())
                .await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(JsonValue::Object(map)) = reply else {
                return Err(self.invalid_return(entry, "object table, nil, or false", &reply));
            };
            if let Some(decision) =
                parse_decision(&map, &entry.event_name).map_err(|e| self.fail(entry, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Deny(reason) => return Ok(HookDecision::Deny(reason)),
                    Decision::Ask(reason) => return Ok(HookDecision::Ask(reason)),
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
                        return Ok(HookDecision::Deny("denied by extension".to_string()));
                    }
                    JsonValue::String(reason) => return Ok(HookDecision::Deny(reason.clone())),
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
        Ok(HookDecision::Continue)
    }

    async fn after_provider_response(&self, message: &mut Message) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::AfterProviderResponse) {
            let payload = json!({
                "type": entry.event_name,
                "message": self.serialize(entry, "message", &*message)?,
            });
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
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
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::BeforeToolCall) {
            let payload = json!({
                "type": entry.event_name,
                "tool_call_id": call.call_id,
                "tool_name": call.tool_name,
                "arguments": call.arguments,
            });
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            let mut tool_name = call.tool_name.clone();
            let mut arguments = call.arguments.clone();
            if let Some(decision) =
                apply_before_tool_reply(self, entry, reply, &mut tool_name, &mut arguments)?
            {
                return Ok(decision);
            }
            call.tool_name = tool_name;
            call.arguments = arguments;
        }
        Ok(HookDecision::Continue)
    }

    async fn before_tool_call_typed(
        &self,
        call: &mut ToolCallPayload,
    ) -> Result<HookDecision, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::BeforeToolCall) {
            let payload = typed_tool_event(entry, call, None);
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            let mut tool_name = call.tool_name.clone();
            let mut arguments = call.arguments.clone();
            if let Some(decision) =
                apply_before_tool_reply(self, entry, reply, &mut tool_name, &mut arguments)?
            {
                return Ok(decision);
            }
            call.tool_name = tool_name;
            call.arguments = arguments;
        }
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::AfterToolCall) {
            let payload = json!({
                "type": entry.event_name,
                "tool_call_id": call.call_id,
                "tool_name": call.tool_name,
                "arguments": call.arguments,
                "result": self.serialize(entry, "result", &*result)?,
            });
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            match parse_after_tool_reply(self, entry, result, reply)? {
                AfterToolOutcome::Continue => {}
                AfterToolOutcome::Replace(replacement) => *result = replacement,
                AfterToolOutcome::Block(reason) => {
                    *result = ToolResult::error_kind(
                        ErrorKind::Permission,
                        format!("tool result blocked: {reason}"),
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    async fn after_tool_call_action(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::AfterToolCall) {
            let result_json = self.serialize(entry, "result", &*result)?;
            let payload = typed_tool_event(entry, call, Some(result_json));
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            match parse_after_tool_reply(self, entry, result, reply)? {
                AfterToolOutcome::Continue => {}
                AfterToolOutcome::Replace(replacement) => *result = replacement,
                AfterToolOutcome::Block(reason) => return Ok(ToolResultAction::Block(reason)),
            }
        }
        Ok(ToolResultAction::Continue)
    }

    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::OnSystemPrompt) {
            let payload = json!({
                "type": entry.event_name,
                "sections": self.serialize(entry, "sections", &*sections)?,
            });
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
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
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
            let parsed = parse_request_context_reply(reply, self.vm.extension_id())
                .map_err(|e| self.fail(entry, e))?;
            items.extend(parsed);
        }
        Ok(items)
    }

    async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::ToolLoadout) {
            let payload = loadout_event(entry, loadout);
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(JsonValue::Object(map)) = reply else {
                return Err(self.invalid_return(entry, "table, nil, or false", &reply));
            };
            for key in map.keys() {
                if !matches!(
                    key.as_str(),
                    "allow_only" | "disable" | "enable" | "deny_namespaces" | "activate_namespaces"
                ) {
                    return Err(self.fail(entry, format!("unknown tool_loadout action `{key}`")));
                }
            }
            if let Some(names) =
                parse_string_list_field(&map, "allow_only").map_err(|e| self.fail(entry, e))?
            {
                loadout.allow_only(names);
            }
            if let Some(names) =
                parse_string_list_field(&map, "disable").map_err(|e| self.fail(entry, e))?
            {
                for name in names {
                    loadout.disable(&name);
                }
            }
            if let Some(ns) =
                parse_string_list_field(&map, "deny_namespaces").map_err(|e| self.fail(entry, e))?
            {
                for namespace in ns {
                    loadout.deny_namespace(&namespace);
                }
            }
            if let Some(names) =
                parse_string_list_field(&map, "enable").map_err(|e| self.fail(entry, e))?
            {
                for name in names {
                    loadout.enable(&name);
                }
            }
            if let Some(ns) = parse_string_list_field(&map, "activate_namespaces")
                .map_err(|e| self.fail(entry, e))?
            {
                for namespace in ns {
                    loadout.activate_namespace(&namespace);
                }
            }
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
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        self.run_model_selection(IsolatedHookKind::ModelSelect, selection)
            .await?;
        Ok(ModelSelectionAction::Continue)
    }

    async fn thinking_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        self.run_model_selection(IsolatedHookKind::ThinkingSelect, selection)
            .await?;
        Ok(ModelSelectionAction::Continue)
    }

    async fn provider_headers(
        &self,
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
                let reply = self.call(entry, payload, CancellationToken::new()).await?;
                parse_provider_headers(self, entry, reply, &mut headers)
            }
            .await;
            result.map_err(|e| e.with_retryable(false).with_phase(ErrorPhase::Setup))?;
        }
        Ok(headers)
    }
}
