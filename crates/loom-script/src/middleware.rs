//! Interception transform middleware backed by Lua callbacks.
//!
//! A registered middleware callback receives the typed input as a table and
//! returns `nil`/`false` to pass or a replacement table with recognized fields
//! applied over the input. Callback errors and malformed returns fail closed:
//! model calls yield a single error event without calling `next`, tool calls
//! return an error result without calling `next`, and compaction and system
//! prompt transforms return an error.

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ErrorKind, ErrorPhase, LoomError, Message, Middleware, ModelCallNext, ModelEvent, ModelRequest,
    ModelStream, SystemPrompt, ToolCallContext, ToolCallNext, ToolDefinition, ToolResult,
};
use loom_ext::ExtensionContext;
use serde_json::{Value as JsonValue, json};

use crate::actor::ActorHandle;
use crate::convert::{LuaReply, json_type_name};
use crate::decision::{parse_messages_json, parse_model_params, parse_sections_json};
use crate::registrations::MiddlewarePoint;

pub(crate) struct LuaMiddleware {
    pub(crate) actor: ActorHandle,
    pub(crate) context: ExtensionContext,
    pub(crate) name: Option<String>,
    pub(crate) callbacks: Vec<(MiddlewarePoint, String)>,
}

impl LuaMiddleware {
    fn callback_key(&self, point: MiddlewarePoint) -> Option<&str> {
        self.callbacks
            .iter()
            .find(|(candidate, _)| *candidate == point)
            .map(|(_, key)| key.as_str())
    }

    fn label(&self, point: MiddlewarePoint) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None => point.as_str().to_string(),
        }
    }

    fn source(&self, point: MiddlewarePoint) -> String {
        match &self.name {
            Some(name) => format!("middleware:{}:{}", name, point.as_str()),
            None => format!("middleware:{}", point.as_str()),
        }
    }

    fn record(&self, point: MiddlewarePoint, message: impl Into<String>) {
        self.actor.record_error(self.source(point), message);
    }

    fn fail(&self, point: MiddlewarePoint, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.record(point, message.clone());
        LoomError::new(
            ErrorKind::Internal,
            format!(
                "extension middleware `{}` failed: {message}",
                self.label(point)
            ),
        )
        .with_phase(ErrorPhase::Middleware)
    }

    async fn call(
        &self,
        point: MiddlewarePoint,
        payload: JsonValue,
    ) -> Result<LuaReply, LoomError> {
        let Some(callback_key) = self.callback_key(point) else {
            return Ok(LuaReply::Nil);
        };
        let result = self
            .actor
            .invoke(callback_key.to_string(), payload, self.context.clone())
            .await;
        self.context.flush_runtime_inputs();
        match result {
            Ok(reply) => Ok(reply),
            Err(message) => Err(self.fail(point, message)),
        }
    }
}

fn invalid_reply(reply: LuaReply) -> String {
    format!("expected table or nil, got {}", reply.type_name())
}

fn error_stream(error: LoomError) -> ModelStream {
    futures::stream::once(async move { ModelEvent::Error(error) }).boxed()
}

fn serialize_request(request: &ModelRequest) -> Result<JsonValue, String> {
    let mut map = serde_json::Map::new();
    map.insert("model".into(), json!(request.model));
    if let Some(system) = &request.system {
        map.insert("system".into(), json!(system));
    }
    map.insert(
        "messages".into(),
        serde_json::to_value(&request.messages).map_err(|e| e.to_string())?,
    );
    map.insert(
        "tools".into(),
        serde_json::to_value(&request.tools).map_err(|e| e.to_string())?,
    );
    map.insert(
        "params".into(),
        serde_json::to_value(&request.params).map_err(|e| e.to_string())?,
    );
    Ok(JsonValue::Object(map))
}

fn apply_model_request(reply: JsonValue, original: &ModelRequest) -> Result<ModelRequest, String> {
    let JsonValue::Object(map) = &reply else {
        return Err(format!("expected table, got {}", json_type_name(&reply)));
    };
    let mut request = original.clone();
    if let Some(value) = map.get("model") {
        match value {
            JsonValue::String(model) => request.model = model.clone(),
            other => {
                return Err(format!(
                    "invalid `model` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    if let Some(value) = map.get("system") {
        match value {
            JsonValue::String(system) => request.system = Some(system.clone()),
            JsonValue::Null => request.system = None,
            other => {
                return Err(format!(
                    "invalid `system` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
    }
    if let Some(value) = map.get("messages") {
        request.messages = parse_messages_json(value.clone())
            .map_err(|e| format!("invalid `messages` value: {e}"))?;
    }
    if let Some(value) = map.get("tools") {
        request.tools =
            parse_tools(value.clone()).map_err(|e| format!("invalid `tools` value: {e}"))?;
    }
    if let Some(value) = map.get("params") {
        request.params = parse_model_params(value.clone())?;
    }
    Ok(request)
}

fn parse_tools(value: JsonValue) -> Result<Vec<ToolDefinition>, String> {
    match value {
        JsonValue::Object(map) if map.is_empty() => Ok(Vec::new()),
        value @ (JsonValue::Array(_) | JsonValue::Object(_)) => {
            serde_json::from_value(value).map_err(|error| error.to_string())
        }
        other => Err(format!("expected table, got {}", json_type_name(&other))),
    }
}

fn apply_tool_call(reply: JsonValue, original: ToolCallContext) -> Result<ToolCallContext, String> {
    let JsonValue::Object(map) = &reply else {
        return Err(format!("expected table, got {}", json_type_name(&reply)));
    };
    let mut call = original;
    if let Some(value) = map.get("tool_call_id") {
        match value {
            JsonValue::String(id) => call.call_id = id.clone(),
            other => {
                return Err(format!(
                    "invalid `tool_call_id` value: expected string, got {}",
                    json_type_name(other)
                ));
            }
        }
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
    if let Some(value) = map.get("arguments") {
        call.arguments = value.clone();
    }
    Ok(call)
}

fn serialize_messages(messages: &[Message]) -> Result<JsonValue, String> {
    serde_json::to_value(messages).map_err(|error| error.to_string())
}

#[async_trait]
impl Middleware for LuaMiddleware {
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        let point = MiddlewarePoint::ModelCall;
        if self.callback_key(point).is_none() {
            return next(request).await;
        }
        let payload = match serialize_request(&request) {
            Ok(payload) => payload,
            Err(error) => {
                return error_stream(
                    self.fail(point, format!("failed to serialize request: {error}")),
                );
            }
        };
        let reply = match self.call(point, payload).await {
            Ok(reply) => reply,
            Err(error) => return error_stream(error),
        };
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(request).await,
            LuaReply::Table(json) => match apply_model_request(json, &request) {
                Ok(transformed) => next(transformed).await,
                Err(message) => error_stream(self.fail(point, message)),
            },
            other => {
                error_stream(self.fail(point, format!("invalid return: {}", invalid_reply(other))))
            }
        }
    }

    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        let point = MiddlewarePoint::ToolCall;
        if self.callback_key(point).is_none() {
            return next(call).await;
        }
        let payload = json!({
            "tool_call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
        });
        let reply = match self.call(point, payload).await {
            Ok(reply) => reply,
            Err(error) => {
                return ToolResult::with_error(error.clone(), error.message);
            }
        };
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(call).await,
            LuaReply::Table(json) => match apply_tool_call(json, call) {
                Ok(transformed) => next(transformed).await,
                Err(message) => {
                    let error = self.fail(point, message);
                    ToolResult::with_error(error.clone(), error.message)
                }
            },
            other => {
                let error = self.fail(point, format!("invalid return: {}", invalid_reply(other)));
                ToolResult::with_error(error.clone(), error.message)
            }
        }
    }

    async fn compaction(
        &self,
        messages: Vec<Message>,
        next: loom_core::CompactionNext,
    ) -> Result<String, LoomError> {
        let point = MiddlewarePoint::Compaction;
        if self.callback_key(point).is_none() {
            return next(messages).await;
        }
        let messages_json = serialize_messages(&messages)
            .map_err(|error| self.fail(point, format!("failed to serialize messages: {error}")))?;
        let payload = json!({ "messages": messages_json });
        let reply = self.call(point, payload).await?;
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(messages).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                if let Some(value) = map.get("result") {
                    return match value {
                        JsonValue::String(result) => Ok(result.clone()),
                        other => Err(self.fail(
                            point,
                            format!(
                                "invalid `result` value: expected string, got {}",
                                json_type_name(other)
                            ),
                        )),
                    };
                }
                if let Some(value) = map.get("messages") {
                    let new_messages = parse_messages_json(value.clone())
                        .map_err(|e| self.fail(point, format!("invalid `messages` value: {e}")))?;
                    return next(new_messages).await;
                }
                Err(self.fail(
                    point,
                    "compaction middleware return must contain `messages` or `result`",
                ))
            }
            LuaReply::Table(other) => Err(self.fail(
                point,
                format!("expected table, got {}", json_type_name(&other)),
            )),
            other => Err(self.fail(point, format!("invalid return: {}", invalid_reply(other)))),
        }
    }

    async fn system_prompt(
        &self,
        prompt: SystemPrompt,
        next: loom_core::SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        let point = MiddlewarePoint::SystemPrompt;
        if self.callback_key(point).is_none() {
            return next(prompt).await;
        }
        let sections = serde_json::to_value(&prompt.sections)
            .map_err(|error| self.fail(point, format!("failed to serialize sections: {error}")))?;
        let payload = json!({
            "sections": sections,
            "prompt": prompt.render(),
        });
        let reply = self.call(point, payload).await?;
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(prompt).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                let Some(value) = map.get("sections") else {
                    return Err(self.fail(
                        point,
                        "invalid system_prompt middleware return: missing `sections`",
                    ));
                };
                let sections = parse_sections_json(value.clone()).map_err(|error| {
                    self.fail(point, format!("invalid `sections` value: {error}"))
                })?;
                next(SystemPrompt { sections }).await
            }
            LuaReply::Table(other) => Err(self.fail(
                point,
                format!("expected table, got {}", json_type_name(&other)),
            )),
            other => Err(self.fail(point, format!("invalid return: {}", invalid_reply(other)))),
        }
    }
}
