//! `Tool`, `Hook`, `Middleware`, and `AbiCommand` adapters backed by an
//! [`IsolatedVm`].

use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, CompactionNext, ContentBlock, ContextTransform, ErrorKind, ErrorPhase, Hook,
    HookDecision, LoomError, Message, Middleware, ModelCallNext, ModelEvent, ModelRequest,
    ModelStream, PromptSection, SystemPrompt, SystemPromptNext, Tool, ToolAnnotations,
    ToolCallContext, ToolCallNext, ToolContext, ToolExposure, ToolResult, ToolScope,
};
use loom_ext::abi::{
    AbiCommand, AbiExecutionScope, CommandContext, CommandOutcome, RichCommandSpec,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::{
    Decision, apply_modify_before_model, apply_sections_json, has_key, parse_decision,
    parse_messages_json, parse_model_params, parse_sections_json, unsupported_decision,
};
use crate::isolated::lua_api::{IsolatedHookKind, IsolatedMiddlewarePoint, IsolatedToolSpec};
use crate::isolated::vm::IsolatedVm;
use crate::tool::convert_tool_result;

fn default_scope() -> AbiExecutionScope {
    AbiExecutionScope::root("default")
}

pub(crate) struct IsolatedTool {
    vm: IsolatedVm,
    spec: IsolatedToolSpec,
}

impl IsolatedTool {
    pub(crate) fn new(vm: IsolatedVm, spec: IsolatedToolSpec) -> Self {
        Self { vm, spec }
    }

    fn failure(&self, message: &str, detail: impl Into<String>) -> ToolResult {
        let detail = detail.into();
        self.vm
            .record_error(format!("tool:{}: {detail}", self.spec.name));
        ToolResult::error(format!(
            "extension tool `{}` {message}: {detail}",
            self.spec.name
        ))
    }
}

#[async_trait]
impl Tool for IsolatedTool {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn description(&self) -> &str {
        &self.spec.description
    }

    fn parameters(&self) -> JsonValue {
        self.spec.parameters.clone()
    }

    fn execution_mode(&self) -> loom_core::ExecutionMode {
        self.spec.execution_mode
    }

    fn timeout(&self) -> Option<Duration> {
        self.spec.timeout
    }

    fn is_read_only(&self) -> bool {
        self.spec.read_only
    }

    fn scope(&self) -> ToolScope {
        self.spec.scope
    }

    fn exposure(&self) -> ToolExposure {
        self.spec.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.spec.namespace.as_deref()
    }

    fn default_active(&self) -> bool {
        self.spec.default_active
    }

    fn annotations(&self) -> ToolAnnotations {
        self.spec.annotations.clone()
    }

    async fn execute(&self, args: JsonValue, ctx: ToolContext) -> ToolResult {
        let reply = self
            .vm
            .call_tool(
                self.spec.callback_key.clone(),
                args,
                ctx.call_id,
                ctx.tool_name,
                default_scope(),
                ctx.cancel,
                ctx.updates,
            )
            .await;
        match reply {
            Ok(reply) => match convert_tool_result(reply) {
                Ok(result) => result,
                Err(message) => self.failure("returned an invalid result", message),
            },
            Err(message) => self.failure("failed", message),
        }
    }
}

#[derive(Clone)]
pub(crate) struct IsolatedHookEntry {
    pub(crate) kind: IsolatedHookKind,
    pub(crate) event_name: String,
    pub(crate) callback_key: String,
}

pub(crate) struct IsolatedHook {
    vm: IsolatedVm,
    hooks: Vec<IsolatedHookEntry>,
}

impl IsolatedHook {
    pub(crate) fn new(vm: IsolatedVm, hooks: Vec<IsolatedHookEntry>) -> Self {
        Self { vm, hooks }
    }

    fn hooks_for(&self, kind: IsolatedHookKind) -> impl Iterator<Item = &IsolatedHookEntry> {
        self.hooks.iter().filter(move |h| h.kind == kind)
    }

    fn fail(&self, entry: &IsolatedHookEntry, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.vm
            .record_error(format!("hook:{}: {message}", entry.event_name));
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `{}` failed: {message}", entry.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }

    async fn call(
        &self,
        entry: &IsolatedHookEntry,
        payload: JsonValue,
        cancel: CancellationToken,
    ) -> Result<LuaReply, LoomError> {
        self.vm
            .invoke(entry.callback_key.clone(), payload, default_scope(), cancel)
            .await
            .map_err(|msg| self.fail(entry, msg))
    }
}

#[async_trait]
impl Hook for IsolatedHook {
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
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.fail(
                    entry,
                    format!(
                        "invalid return from {} hook: expected table, nil, or false, got {}",
                        entry.event_name,
                        reply.type_name()
                    ),
                ));
            };
            let JsonValue::Object(map) = &json else {
                return Err(self.fail(entry, "expected object table"));
            };
            if let Some(decision) =
                parse_decision(map, &entry.event_name).map_err(|e| self.fail(entry, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Deny(reason) => return Ok(HookDecision::Deny(reason)),
                    Decision::Ask(reason) => return Ok(HookDecision::Ask(reason)),
                    Decision::Modify => {
                        apply_tool_rewrite(map, call).map_err(|e| self.fail(entry, e))?;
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
                    JsonValue::String(reason) => {
                        return Ok(HookDecision::Deny(reason.clone()));
                    }
                    other => {
                        return Err(self.fail(
                            entry,
                            format!(
                                "invalid `deny` value: expected string or boolean, got {}",
                                json_type_name(other)
                            ),
                        ));
                    }
                }
            }
            if has_key(map, "arguments") || has_key(map, "tool_name") {
                apply_tool_rewrite(map, call).map_err(|e| self.fail(entry, e))?;
            } else if !has_key(map, "deny") {
                call.arguments = json;
            }
        }
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::AfterToolCall) {
            let result_json = serde_json::to_value(&*result)
                .map_err(|e| self.fail(entry, format!("failed to serialize result: {e}")))?;
            let payload = json!({
                "type": entry.event_name,
                "tool_call_id": call.call_id,
                "tool_name": call.tool_name,
                "arguments": call.arguments,
                "result": result_json,
            });
            let reply = self.call(entry, payload, call.cancel.clone()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.fail(
                    entry,
                    format!(
                        "invalid return from {} hook: expected table, nil, or false, got {}",
                        entry.event_name,
                        reply.type_name()
                    ),
                ));
            };
            let JsonValue::Object(map) = &json else {
                return Err(self.fail(entry, "expected object table"));
            };
            if let Some(decision) =
                parse_decision(map, &entry.event_name).map_err(|e| self.fail(entry, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Modify => {
                        if let Some(value) = map.get("result") {
                            *result = serde_json::from_value(value.clone())
                                .map_err(|e| self.fail(entry, format!("invalid `result`: {e}")))?;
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
            if let Some(JsonValue::String(reason)) = map.get("block") {
                *result = ToolResult::error_kind(
                    ErrorKind::Permission,
                    format!("tool result blocked: {reason}"),
                );
                return Ok(());
            }
            if let Some(JsonValue::String(error)) = map.get("error") {
                *result = ToolResult::error(error.clone());
                continue;
            }
            if let Some(content) = map.get("content") {
                match content {
                    JsonValue::String(text) => {
                        result.content = vec![ContentBlock::text(text.clone())];
                    }
                    JsonValue::Array(_) | JsonValue::Object(_) => {
                        result.content = serde_json::from_value(content.clone())
                            .map_err(|e| self.fail(entry, format!("invalid `content`: {e}")))?;
                    }
                    other => {
                        return Err(self.fail(
                            entry,
                            format!(
                                "invalid `content`: expected string or table, got {}",
                                json_type_name(other)
                            ),
                        ));
                    }
                }
            }
            if let Some(JsonValue::Bool(is_error)) = map.get("is_error") {
                result.is_error = *is_error;
            }
        }
        Ok(())
    }

    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::OnSystemPrompt) {
            let sections_json = serde_json::to_value(&*sections)
                .map_err(|e| self.fail(entry, format!("failed to serialize sections: {e}")))?;
            let payload = json!({
                "type": entry.event_name,
                "sections": sections_json,
            });
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.fail(entry, "expected table, nil, or false"));
            };
            match json {
                JsonValue::Object(map) if map.contains_key("sections") => {
                    let value = map.get("sections").cloned().unwrap_or(JsonValue::Null);
                    apply_sections_json(value, sections, "sections")
                        .map_err(|e| self.fail(entry, e))?;
                }
                other => {
                    apply_sections_json(other, sections, "sections")
                        .map_err(|e| self.fail(entry, e))?;
                }
            }
        }
        Ok(())
    }

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::TransformContext) {
            let messages = serde_json::to_value(&*context.messages)
                .map_err(|e| self.fail(entry, format!("failed to serialize messages: {e}")))?;
            let sections = serde_json::to_value(&context.system_prompt.sections)
                .map_err(|e| self.fail(entry, format!("failed to serialize sections: {e}")))?;
            let tools = serde_json::to_value(context.tools)
                .map_err(|e| self.fail(entry, format!("failed to serialize tools: {e}")))?;
            let params = serde_json::to_value(context.params)
                .map_err(|e| self.fail(entry, format!("failed to serialize params: {e}")))?;
            let payload = json!({
                "type": entry.event_name,
                "messages": messages,
                "system_prompt": {
                    "sections": sections,
                    "prompt": context.system_prompt.render(),
                },
                "tools": tools,
                "params": params,
            });
            let reply = self.call(entry, payload, CancellationToken::new()).await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(json) = reply else {
                return Err(self.fail(entry, "expected table, nil, or false"));
            };
            match json {
                JsonValue::Array(_) => {
                    *context.messages =
                        parse_messages_json(json).map_err(|e| self.fail(entry, e))?;
                }
                JsonValue::Object(map) => {
                    if let Some(decision) =
                        parse_decision(&map, &entry.event_name).map_err(|e| self.fail(entry, e))?
                    {
                        unsupported_decision(&entry.event_name, decision.clone())
                            .map_err(|e| self.fail(entry, e))?;
                        if matches!(decision, Decision::Continue) {
                            continue;
                        }
                    }
                    if let Some(messages_val) = map.get("messages") {
                        *context.messages = parse_messages_json(messages_val.clone())
                            .map_err(|e| self.fail(entry, e))?;
                    }
                }
                other => {
                    return Err(self.fail(
                        entry,
                        format!("expected table, got {}", json_type_name(&other)),
                    ));
                }
            }
        }
        Ok(())
    }

    async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        for entry in self.hooks_for(IsolatedHookKind::BeforeProviderRequest) {
            let messages = serde_json::to_value(&request.messages)
                .map_err(|e| self.fail(entry, format!("failed to serialize messages: {e}")))?;
            let tools = serde_json::to_value(&request.tools)
                .map_err(|e| self.fail(entry, format!("failed to serialize tools: {e}")))?;
            let params = serde_json::to_value(&request.params)
                .map_err(|e| self.fail(entry, format!("failed to serialize params: {e}")))?;
            let mut payload = Map::new();
            payload.insert("type".to_string(), json!(entry.event_name));
            payload.insert("model".to_string(), json!(request.model));
            if let Some(system) = &request.system {
                payload.insert("system".to_string(), json!(system));
            }
            payload.insert("messages".to_string(), messages);
            payload.insert("tools".to_string(), tools);
            payload.insert("params".to_string(), params);
            let reply = self
                .call(entry, JsonValue::Object(payload), CancellationToken::new())
                .await?;
            if reply.is_pass() {
                continue;
            }
            let LuaReply::Table(JsonValue::Object(map)) = reply else {
                return Err(self.fail(entry, "expected object table, nil, or false"));
            };
            if let Some(decision) =
                parse_decision(&map, &entry.event_name).map_err(|e| self.fail(entry, e))?
            {
                match decision {
                    Decision::Continue => continue,
                    Decision::Deny(reason) => return Ok(HookDecision::Deny(reason)),
                    Decision::Ask(reason) => return Ok(HookDecision::Ask(reason)),
                    Decision::Modify => {
                        apply_modify_before_model(&map, request)
                            .map_err(|e| self.fail(entry, e))?;
                        continue;
                    }
                }
            }
            if let Some(JsonValue::String(reason)) = map.get("deny") {
                return Ok(HookDecision::Deny(reason.clone()));
            }
            apply_modify_before_model(&map, request).map_err(|e| self.fail(entry, e))?;
        }
        Ok(HookDecision::Continue)
    }
}

fn apply_tool_rewrite(
    map: &Map<String, JsonValue>,
    call: &mut ToolCallContext,
) -> Result<(), String> {
    if let Some(value) = map.get("arguments") {
        call.arguments = value.clone();
    }
    if let Some(value) = map.get("tool_name") {
        match value {
            JsonValue::String(name) => call.tool_name = name.clone(),
            other => {
                return Err(format!(
                    "invalid `tool_name` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    Ok(())
}

pub(crate) struct IsolatedMiddleware {
    vm: IsolatedVm,
    id: String,
    callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
}

impl IsolatedMiddleware {
    pub(crate) fn new(
        vm: IsolatedVm,
        id: String,
        callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
    ) -> Self {
        Self { vm, id, callbacks }
    }

    fn key(&self, point: IsolatedMiddlewarePoint) -> Option<&str> {
        self.callbacks
            .iter()
            .find(|(p, _)| *p == point)
            .map(|(_, k)| k.as_str())
    }

    fn fail(&self, point: IsolatedMiddlewarePoint, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.vm.record_error(format!(
            "middleware:{}:{}: {message}",
            self.id,
            point.as_str()
        ));
        LoomError::new(
            ErrorKind::Internal,
            format!("extension middleware `{}` failed: {message}", self.id),
        )
        .with_phase(ErrorPhase::Middleware)
    }

    async fn call(
        &self,
        point: IsolatedMiddlewarePoint,
        payload: JsonValue,
        cancel: CancellationToken,
    ) -> Result<LuaReply, LoomError> {
        let Some(key) = self.key(point) else {
            return Ok(LuaReply::Nil);
        };
        self.vm
            .invoke(key.to_string(), payload, default_scope(), cancel)
            .await
            .map_err(|msg| self.fail(point, msg))
    }
}

fn error_stream(error: LoomError) -> ModelStream {
    futures::stream::once(async move { ModelEvent::Error(error) }).boxed()
}

#[async_trait]
impl Middleware for IsolatedMiddleware {
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        let point = IsolatedMiddlewarePoint::ModelCall;
        if self.key(point).is_none() {
            return next(request).await;
        }
        let Ok(messages) = serde_json::to_value(&request.messages) else {
            return error_stream(self.fail(point, "failed to serialize messages"));
        };
        let Ok(tools) = serde_json::to_value(&request.tools) else {
            return error_stream(self.fail(point, "failed to serialize tools"));
        };
        let Ok(params) = serde_json::to_value(&request.params) else {
            return error_stream(self.fail(point, "failed to serialize params"));
        };
        let mut payload = Map::new();
        payload.insert("model".into(), json!(request.model));
        if let Some(system) = &request.system {
            payload.insert("system".into(), json!(system));
        }
        payload.insert("messages".into(), messages);
        payload.insert("tools".into(), tools);
        payload.insert("params".into(), params);
        let reply = match self
            .call(point, JsonValue::Object(payload), CancellationToken::new())
            .await
        {
            Ok(reply) => reply,
            Err(error) => return error_stream(error),
        };
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(request).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                let mut updated = request;
                if let Some(JsonValue::String(model)) = map.get("model") {
                    updated.model = model.clone();
                }
                if let Some(value) = map.get("system") {
                    updated.system = value.as_str().map(str::to_string);
                }
                if let Some(value) = map.get("messages") {
                    match parse_messages_json(value.clone()) {
                        Ok(messages) => updated.messages = messages,
                        Err(e) => return error_stream(self.fail(point, e)),
                    }
                }
                if let Some(value) = map.get("params") {
                    match parse_model_params(value.clone()) {
                        Ok(params) => updated.params = params,
                        Err(e) => return error_stream(self.fail(point, e)),
                    }
                }
                next(updated).await
            }
            other => error_stream(self.fail(
                point,
                format!("expected object table or nil, got {}", other.type_name()),
            )),
        }
    }

    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        let point = IsolatedMiddlewarePoint::ToolCall;
        if self.key(point).is_none() {
            return next(call).await;
        }
        let payload = json!({
            "tool_call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
        });
        let reply = match self.call(point, payload, call.cancel.clone()).await {
            Ok(reply) => reply,
            Err(error) => return ToolResult::with_error(error.clone(), error.message),
        };
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(call).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                let mut updated = call;
                if let Err(e) = apply_tool_rewrite(&map, &mut updated) {
                    let error = self.fail(point, e);
                    return ToolResult::with_error(error.clone(), error.message);
                }
                next(updated).await
            }
            other => {
                let error = self.fail(
                    point,
                    format!("expected object table or nil, got {}", other.type_name()),
                );
                ToolResult::with_error(error.clone(), error.message)
            }
        }
    }

    async fn compaction(
        &self,
        messages: Vec<Message>,
        next: CompactionNext,
    ) -> Result<String, LoomError> {
        let point = IsolatedMiddlewarePoint::Compaction;
        if self.key(point).is_none() {
            return next(messages).await;
        }
        let serialized = serde_json::to_value(&messages)
            .map_err(|e| self.fail(point, format!("failed to serialize messages: {e}")))?;
        let reply = self
            .call(
                point,
                json!({ "messages": serialized }),
                CancellationToken::new(),
            )
            .await?;
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(messages).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                if let Some(JsonValue::String(result)) = map.get("result") {
                    return Ok(result.clone());
                }
                if let Some(value) = map.get("messages") {
                    let parsed =
                        parse_messages_json(value.clone()).map_err(|e| self.fail(point, e))?;
                    return next(parsed).await;
                }
                Err(self.fail(
                    point,
                    "compaction middleware must return `messages` or `result`",
                ))
            }
            other => Err(self.fail(
                point,
                format!("expected object table or nil, got {}", other.type_name()),
            )),
        }
    }

    async fn system_prompt(
        &self,
        prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        let point = IsolatedMiddlewarePoint::SystemPrompt;
        if self.key(point).is_none() {
            return next(prompt).await;
        }
        let sections = serde_json::to_value(&prompt.sections)
            .map_err(|e| self.fail(point, format!("failed to serialize sections: {e}")))?;
        let reply = self
            .call(
                point,
                json!({ "sections": sections, "prompt": prompt.render() }),
                CancellationToken::new(),
            )
            .await?;
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(prompt).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                let value = map
                    .get("sections")
                    .cloned()
                    .ok_or_else(|| self.fail(point, "missing `sections`"))?;
                let parsed = parse_sections_json(value).map_err(|e| self.fail(point, e))?;
                next(SystemPrompt { sections: parsed }).await
            }
            other => Err(self.fail(
                point,
                format!("expected object table or nil, got {}", other.type_name()),
            )),
        }
    }
}

pub(crate) struct IsolatedCommand {
    vm: IsolatedVm,
    spec: RichCommandSpec,
    callback_key: String,
}

impl IsolatedCommand {
    pub(crate) fn new(vm: IsolatedVm, spec: RichCommandSpec, callback_key: String) -> Self {
        Self {
            vm,
            spec,
            callback_key,
        }
    }
}

#[async_trait]
impl AbiCommand for IsolatedCommand {
    fn spec(&self) -> RichCommandSpec {
        self.spec.clone()
    }

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        let reply = self
            .vm
            .call_command(
                self.callback_key.clone(),
                args.to_string(),
                ctx.scope,
                ctx.cancel,
            )
            .await
            .map_err(|msg| {
                self.vm
                    .record_error(format!("command:{}: {msg}", self.spec.name));
                LoomError::new(
                    ErrorKind::Internal,
                    format!("extension command `{}` failed: {msg}", self.spec.name),
                )
            })?;
        let output = match reply {
            LuaReply::Nil => None,
            LuaReply::String(text) => Some(text),
            LuaReply::Bool(b) => Some(b.to_string()),
            LuaReply::Number(n) => Some(n.to_string()),
            LuaReply::Table(value) => Some(serde_json::to_string(&value).map_err(|e| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to serialize output: {e}"),
                )
            })?),
        };
        Ok(CommandOutcome {
            output,
            output_mode: Some(self.spec.output_mode),
        })
    }
}
