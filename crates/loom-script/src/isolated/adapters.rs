//! `Tool`, `Middleware`, `ModelProvider`, `AbiCommand`,
//! `AbiSessionMutationHandler`, and `AbiResourceDiscoveryHook` adapters backed
//! by an [`IsolatedVm`].

use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, CompactionNext, ErrorKind, ErrorPhase, LoomError, Message, Middleware,
    ModelCallNext, ModelEvent, ModelProvider, ModelRequest, ModelStream, SystemPrompt,
    SystemPromptNext, Tool, ToolAnnotations, ToolCallContext, ToolCallNext, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use loom_ext::abi::{
    AbiCommand, AbiExecutionScope, AbiResourceDiscoveryHook, AbiSessionMutationHandler, CallLease,
    CommandContext, CommandOutcome, ModelCallDecision, ModelRequestPatch, RichCommandSpec,
    SessionMutation, SessionMutationDecision, ToolCallDecision, WireSessionMutationDecision,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::{LuaReply, json_type_name};
use crate::decision::{parse_messages_json, parse_model_params, parse_sections_json};
use crate::isolated::lua_api::{
    IsolatedMiddlewarePoint, IsolatedSessionMutationKind, IsolatedToolSpec,
};
use crate::isolated::vm::IsolatedVm;
use crate::tool::convert_tool_result;

pub(crate) struct IsolatedTool {
    vm: IsolatedVm,
    spec: IsolatedToolSpec,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedTool {
    pub(crate) fn new(
        vm: IsolatedVm,
        spec: IsolatedToolSpec,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            spec,
            bound_scope,
            bound_lease,
        }
    }

    fn resolve_scope(&self) -> AbiExecutionScope {
        self.bound_scope
            .clone()
            .unwrap_or_else(|| self.vm.current_scope())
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
        let argument_digest = loom_core::canonical_arguments_digest(&args);
        let operation_id = ctx
            .execution
            .operation_id
            .clone()
            .unwrap_or_else(|| ctx.call_id.clone());
        let call_id = ctx.call_id.clone();
        let tool_name = ctx.tool_name.clone();
        let attempt = ctx.attempt;
        let reply = self
            .vm
            .call_tool(
                self.spec.callback_key.clone(),
                args,
                ctx.call_id.clone(),
                ctx.tool_name.clone(),
                ctx.resume.clone(),
                self.resolve_scope(),
                self.bound_lease.clone(),
                ctx.cancel.clone(),
                ctx.updates.clone(),
            )
            .await;
        match reply {
            Ok(LuaReply::Table(JsonValue::Object(map)))
                if map.get("suspend").is_some_and(|v| !v.is_null()) =>
            {
                let suspend_val = map.get("suspend").expect("checked above");
                let request = match loom_ext::abi::parse_tool_suspend_payload(
                    suspend_val,
                    &call_id,
                    &tool_name,
                    &operation_id,
                    attempt,
                    &argument_digest,
                    self.vm.extension_id(),
                    self.vm.generation(),
                ) {
                    Ok(req) => req,
                    Err(err) => {
                        self.vm
                            .record_error(format!("tool:{}: {}", self.spec.name, err.message));
                        return ToolResult::with_error(
                            err.clone(),
                            format!(
                                "extension tool `{}` returned an invalid suspend payload: {}",
                                self.spec.name, err.message
                            ),
                        );
                    }
                };
                if let Err(err) = ctx.request_suspension(request) {
                    return self.failure("cannot suspend", err.message);
                }
                ToolResult::text("suspended")
            }
            Ok(reply) => match convert_tool_result(reply) {
                Ok(result) => result,
                Err(message) => self.failure("returned an invalid result", message),
            },
            Err(message) => self.failure("failed", message),
        }
    }
}

pub(crate) struct IsolatedMiddleware {
    vm: IsolatedVm,
    id: String,
    callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedMiddleware {
    pub(crate) fn new(
        vm: IsolatedVm,
        id: String,
        callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            id,
            callbacks,
            bound_scope,
            bound_lease,
        }
    }

    fn resolve_scope(&self) -> AbiExecutionScope {
        self.bound_scope
            .clone()
            .unwrap_or_else(|| self.vm.current_scope())
    }

    fn key(&self, point: IsolatedMiddlewarePoint) -> Option<&str> {
        self.callbacks
            .iter()
            .find(|(p, _)| *p == point)
            .map(|(_, k)| k.as_str())
    }

    fn fail(&self, point: IsolatedMiddlewarePoint, message: impl Into<String>) -> LoomError {
        self.fail_kind(point, ErrorKind::Internal, message)
    }

    fn fail_kind(
        &self,
        point: IsolatedMiddlewarePoint,
        kind: ErrorKind,
        message: impl Into<String>,
    ) -> LoomError {
        let message = message.into();
        self.vm.record_error(format!(
            "middleware:{}:{}: {message}",
            self.id,
            point.as_str()
        ));
        LoomError::new(
            kind,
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
        let is_cancelled = cancel.clone();
        self.vm
            .invoke_with_lease(
                key.to_string(),
                payload,
                self.resolve_scope(),
                self.bound_lease.clone(),
                cancel,
            )
            .await
            .map_err(|msg| {
                if is_cancelled.is_cancelled() || msg == "extension callback cancelled" {
                    LoomError::cancel().with_phase(ErrorPhase::Middleware)
                } else {
                    self.fail(point, msg)
                }
            })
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
            .call(
                point,
                JsonValue::Object(payload),
                request.attempt.cancel.clone(),
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => return error_stream(error),
        };
        match reply {
            LuaReply::Nil | LuaReply::Bool(false) => next(request).await,
            LuaReply::Table(JsonValue::Object(map)) => {
                if map.contains_key("action") {
                    let decision: ModelCallDecision =
                        match serde_json::from_value(JsonValue::Object(map)) {
                            Ok(decision) => decision,
                            Err(e) => {
                                return error_stream(self.fail_kind(
                                    point,
                                    ErrorKind::InvalidRequest,
                                    e.to_string(),
                                ));
                            }
                        };
                    return match decision {
                        ModelCallDecision::Proceed { request: patch } => {
                            let mut updated = request;
                            if let Some(patch) = patch {
                                apply_model_request_patch(&mut updated, patch);
                            }
                            next(updated).await
                        }
                        ModelCallDecision::ShortCircuit { message } => {
                            futures::stream::once(async move { ModelEvent::Message(message) })
                                .boxed()
                        }
                        ModelCallDecision::Error { error } => {
                            error_stream(error.to_loom_error(ErrorPhase::Middleware))
                        }
                        ModelCallDecision::Accept | ModelCallDecision::Replace { .. } => {
                            error_stream(self.fail_kind(
                                point,
                                ErrorKind::InvalidRequest,
                                "accept/replace decisions are only valid in response phase",
                            ))
                        }
                    };
                }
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
                // Per contract: wire `tool_call` middleware cannot rewrite
                // approved tool arguments or tool names (use `tool.before`).
                // Check before deserializing `ToolCallDecision` so extra keys
                // on `action = "proceed"` fail closed instead of being ignored.
                if map.contains_key("arguments") || map.contains_key("tool_name") {
                    let error = self
                        .fail(
                            point,
                            "tool_call middleware cannot rewrite approved tool arguments; use tool.before hook",
                        );
                    return ToolResult::with_error(
                        LoomError::new(ErrorKind::InvalidRequest, error.message.clone())
                            .with_phase(ErrorPhase::Middleware),
                        error.message,
                    );
                }
                if map.contains_key("action") {
                    let decision: ToolCallDecision =
                        match serde_json::from_value(JsonValue::Object(map)) {
                            Ok(decision) => decision,
                            Err(e) => {
                                let error =
                                    self.fail_kind(point, ErrorKind::InvalidRequest, e.to_string());
                                return ToolResult::with_error(error.clone(), error.message);
                            }
                        };
                    return match decision {
                        ToolCallDecision::Proceed => next(call).await,
                        ToolCallDecision::ShortCircuit { result } => result.into_tool_result(),
                        ToolCallDecision::Error { error } => {
                            let loom_err = error.to_loom_error(ErrorPhase::Middleware);
                            ToolResult::with_error(loom_err.clone(), loom_err.message)
                        }
                    };
                }
                if !map.is_empty() {
                    let error = self.fail_kind(
                        point,
                        ErrorKind::InvalidRequest,
                        "expected ToolCallDecision (`action`: proceed|short_circuit|error), nil, or empty table",
                    );
                    return ToolResult::with_error(error.clone(), error.message);
                }
                next(call).await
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
                    let parsed = parse_messages_json(value.clone())
                        .map_err(|e| self.fail_kind(point, ErrorKind::InvalidRequest, e))?;
                    return next(parsed).await;
                }
                Err(self.fail_kind(
                    point,
                    ErrorKind::InvalidRequest,
                    "compaction middleware must return `messages` or `result`",
                ))
            }
            other => Err(self.fail_kind(
                point,
                ErrorKind::InvalidRequest,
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
                let value = map.get("sections").cloned().ok_or_else(|| {
                    self.fail_kind(point, ErrorKind::InvalidRequest, "missing `sections`")
                })?;
                let parsed = parse_sections_json(value)
                    .map_err(|e| self.fail_kind(point, ErrorKind::InvalidRequest, e))?;
                next(SystemPrompt { sections: parsed }).await
            }
            other => Err(self.fail_kind(
                point,
                ErrorKind::InvalidRequest,
                format!("expected object table or nil, got {}", other.type_name()),
            )),
        }
    }
}

fn apply_model_request_patch(request: &mut ModelRequest, patch: ModelRequestPatch) {
    if let Some(model) = patch.model {
        request.model = model;
    }
    if let Some(system) = patch.system {
        request.system = Some(system);
    }
    if let Some(messages) = patch.messages {
        request.messages = messages;
    }
    if let Some(tools) = patch.tools {
        request.tools = tools;
    }
    if let Some(params) = patch.params {
        request.params = params;
    }
}

pub(crate) struct IsolatedProvider {
    vm: IsolatedVm,
    name: String,
    callback_key: String,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedProvider {
    pub(crate) fn new(
        vm: IsolatedVm,
        name: String,
        callback_key: String,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            name,
            callback_key,
            bound_scope,
            bound_lease,
        }
    }

    fn resolve_scope(&self) -> AbiExecutionScope {
        self.bound_scope
            .clone()
            .unwrap_or_else(|| self.vm.current_scope())
    }

    fn provider_error_stream(&self, message: String) -> ModelStream {
        self.vm
            .record_error(format!("provider:{}: {message}", self.name));
        let event = ModelEvent::Error(LoomError::provider(format!(
            "extension provider `{}` failed: {message}",
            self.name
        )));
        futures::stream::once(async move { event }).boxed()
    }
}

impl ModelProvider for IsolatedProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut payload = Map::new();
        payload.insert("model".into(), json!(request.model));
        if let Some(system) = &request.system {
            payload.insert("system".into(), json!(system));
        }
        let Ok(messages) = serde_json::to_value(&request.messages) else {
            return self.provider_error_stream("failed to serialize messages".to_string());
        };
        let Ok(tools) = serde_json::to_value(&request.tools) else {
            return self.provider_error_stream("failed to serialize tools".to_string());
        };
        let Ok(params) = serde_json::to_value(&request.params) else {
            return self.provider_error_stream("failed to serialize params".to_string());
        };
        payload.insert("messages".into(), messages);
        payload.insert("tools".into(), tools);
        payload.insert("params".into(), params);

        let (events, receiver) = futures::channel::mpsc::unbounded::<ModelEvent>();
        if let Err(message) = self.vm.send_stream(
            self.callback_key.clone(),
            self.name.clone(),
            JsonValue::Object(payload),
            self.resolve_scope(),
            self.bound_lease.clone(),
            request.attempt.cancel.clone(),
            events,
        ) {
            return self.provider_error_stream(message);
        }
        receiver.boxed()
    }
}

pub(crate) struct IsolatedCommand {
    vm: IsolatedVm,
    spec: RichCommandSpec,
    callback_key: String,
    complete_callback_key: Option<String>,
    bound_lease: Option<CallLease>,
}

impl IsolatedCommand {
    pub(crate) fn new(
        vm: IsolatedVm,
        spec: RichCommandSpec,
        callback_key: String,
        complete_callback_key: Option<String>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            spec,
            callback_key,
            complete_callback_key,
            bound_lease,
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
                self.bound_lease.clone(),
                ctx.cancel,
            )
            .await
            .map_err(|msg| {
                self.vm
                    .record_error(format!("command:{}: {msg}", self.spec.name));
                LoomError::tool(format!(
                    "extension command `{}` failed: {msg}",
                    self.spec.name
                ))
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

    fn supports_completion(&self) -> bool {
        self.complete_callback_key.is_some()
    }

    async fn complete(
        &self,
        prefix: &str,
        ctx: CommandContext,
    ) -> Result<Vec<loom_ext::abi::CommandCompletionItem>, LoomError> {
        let Some(callback_key) = self.complete_callback_key.clone() else {
            return Ok(Vec::new());
        };
        let is_cancelled = ctx.cancel.clone();
        let reply = self
            .vm
            .invoke_with_lease(
                callback_key,
                serde_json::json!({
                    "command": self.spec.name,
                    "prefix": prefix,
                }),
                ctx.scope,
                self.bound_lease.clone(),
                ctx.cancel,
            )
            .await
            .map_err(|msg| {
                if is_cancelled.is_cancelled() || msg == "extension callback cancelled" {
                    LoomError::cancel()
                } else {
                    self.vm
                        .record_error(format!("command_complete:{}: {msg}", self.spec.name));
                    LoomError::tool(format!(
                        "extension command `{}` completion failed: {msg}",
                        self.spec.name
                    ))
                }
            })?;
        parse_command_completion_reply(&self.spec.name, reply)
    }
}

fn parse_command_completion_reply(
    command: &str,
    reply: LuaReply,
) -> Result<Vec<loom_ext::abi::CommandCompletionItem>, LoomError> {
    let raw_items = match reply {
        LuaReply::Nil => return Ok(Vec::new()),
        LuaReply::Table(JsonValue::Array(items)) => items,
        LuaReply::Table(JsonValue::Object(map)) if map.is_empty() => return Ok(Vec::new()),
        other => {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "extension command `{command}` complete callback must return array or nil, got {}",
                    other.type_name()
                ),
            ));
        }
    };
    let mut items = Vec::with_capacity(raw_items.len());
    for (idx, value) in raw_items.into_iter().enumerate() {
        let item = match value {
            JsonValue::String(label) => loom_ext::abi::CommandCompletionItem {
                id: format!("{command}:{label}"),
                insert_text: label.clone(),
                label,
                description: None,
                disambiguator: None,
            },
            JsonValue::Object(map) => {
                let label = map
                    .get("label")
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| {
                        LoomError::new(
                            ErrorKind::InvalidRequest,
                            format!(
                                "extension command `{command}` completion item {idx} missing string `label`"
                            ),
                        )
                    })?
                    .to_string();
                let insert_text = map
                    .get("insert_text")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| label.clone());
                let id = map
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{command}:{insert_text}"));
                let description = map
                    .get("description")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                let disambiguator = map
                    .get("disambiguator")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                loom_ext::abi::CommandCompletionItem {
                    id,
                    label,
                    insert_text,
                    description,
                    disambiguator,
                }
            }
            other => {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "extension command `{command}` completion item {idx} must be string or table, got {other}"
                    ),
                ));
            }
        };
        items.push(item);
    }
    let (sanitized, _) = loom_ext::abi::sanitize_command_completion_items(
        items,
        loom_ext::abi::MAX_COMMAND_COMPLETION_ITEMS,
    );
    Ok(sanitized)
}

pub(crate) struct IsolatedSessionMutationHandler {
    vm: IsolatedVm,
    kind: IsolatedSessionMutationKind,
    event_name: String,
    callback_key: String,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedSessionMutationHandler {
    pub(crate) fn new(
        vm: IsolatedVm,
        kind: IsolatedSessionMutationKind,
        event_name: String,
        callback_key: String,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            kind,
            event_name,
            callback_key,
            bound_scope,
            bound_lease,
        }
    }

    fn fail(&self, message: impl Into<String>) -> LoomError {
        self.fail_kind(ErrorKind::Internal, message)
    }

    fn fail_kind(&self, kind: ErrorKind, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.vm
            .record_error(format!("hook:{}: {message}", self.event_name));
        LoomError::new(
            kind,
            format!("extension hook `{}` failed: {message}", self.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }
}

#[async_trait]
impl AbiSessionMutationHandler for IsolatedSessionMutationHandler {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        if !self.kind.matches(mutation) {
            return Ok(SessionMutationDecision::Continue);
        }
        let mut payload = serde_json::to_value(mutation)
            .map_err(|e| self.fail(format!("failed to serialize session mutation: {e}")))?;
        if let JsonValue::Object(map) = &mut payload {
            map.insert("type".to_string(), json!(self.event_name));
        }
        let active_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let reply = self
            .vm
            .invoke_with_lease(
                self.callback_key.clone(),
                payload,
                active_scope,
                self.bound_lease.clone(),
                CancellationToken::new(),
            )
            .await
            .map_err(|e| self.fail(e))?;
        parse_session_mutation_decision(reply)
            .map_err(|e| self.fail_kind(ErrorKind::InvalidRequest, e))
    }
}

fn parse_session_mutation_decision(reply: LuaReply) -> Result<SessionMutationDecision, String> {
    match reply {
        LuaReply::Nil | LuaReply::Bool(false) => Ok(SessionMutationDecision::Continue),
        LuaReply::Table(JsonValue::Object(map)) => {
            if map.contains_key("action") {
                let wire: WireSessionMutationDecision =
                    serde_json::from_value(JsonValue::Object(map))
                        .map_err(|e| format!("invalid WireSessionMutationDecision: {e}"))?;
                if let WireSessionMutationDecision::Veto { ref reason } = wire
                    && reason.is_empty()
                {
                    return Err(
                        "invalid session mutation veto: `action` reason must not be empty"
                            .to_string(),
                    );
                }
                return Ok(wire.into_decision());
            }
            for key in ["veto", "deny"] {
                if let Some(value) = map.get(key) {
                    return match value {
                        JsonValue::String(reason) if !reason.is_empty() => {
                            Ok(SessionMutationDecision::Veto(reason.clone()))
                        }
                        JsonValue::String(_) => Err(format!(
                            "invalid session mutation `{key}` reason: must not be empty"
                        )),
                        other => Err(format!(
                            "invalid session mutation `{key}` reason: expected non-empty string, got {}",
                            json_type_name(other)
                        )),
                    };
                }
            }
            Err("invalid session mutation decision: expected `{ veto = ... }`, `{ deny = ... }`, or `{ action = \"veto\", reason = ... }`".to_string())
        }
        LuaReply::Table(JsonValue::Array(_)) => {
            Err("invalid session mutation decision: expected table object, got array".to_string())
        }
        other => Err(format!(
            "invalid session mutation decision: expected table or nil, got {}",
            other.type_name()
        )),
    }
}

pub(crate) struct IsolatedResourceDiscoveryHook {
    vm: IsolatedVm,
    event_name: String,
    callback_key: String,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedResourceDiscoveryHook {
    pub(crate) fn new(
        vm: IsolatedVm,
        event_name: String,
        callback_key: String,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            event_name,
            callback_key,
            bound_scope,
            bound_lease,
        }
    }

    fn fail(&self, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.vm
            .record_error(format!("hook:{}: {message}", self.event_name));
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `{}` failed: {message}", self.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }
}

#[async_trait]
impl AbiResourceDiscoveryHook for IsolatedResourceDiscoveryHook {
    async fn discover(
        &self,
        context: JsonValue,
        scope: &AbiExecutionScope,
    ) -> Result<JsonValue, LoomError> {
        let mut payload = match context {
            JsonValue::Object(map) => map,
            _ => Map::new(),
        };
        payload.insert("type".to_string(), json!(self.event_name));
        payload.insert("event".to_string(), json!(self.event_name));
        let active_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let reply = self
            .vm
            .invoke_with_lease(
                self.callback_key.clone(),
                JsonValue::Object(payload),
                active_scope,
                self.bound_lease.clone(),
                CancellationToken::new(),
            )
            .await
            .map_err(|e| self.fail(e))?;
        if reply.is_pass() {
            return Ok(json!({ "skills": [], "prompts": [], "themes": [] }));
        }
        let LuaReply::Table(JsonValue::Object(mut map)) = reply else {
            return Err(self.fail(format!(
                "invalid return from {} hook: expected table or nil, got {}",
                self.event_name,
                reply.type_name()
            )));
        };
        // Empty Lua tables serialize as `{}`; normalize list fields to `[]`.
        for key in ["skills", "prompts", "themes"] {
            if matches!(map.get(key), Some(JsonValue::Object(empty)) if empty.is_empty()) {
                map.insert(key.to_string(), json!([]));
            }
        }
        Ok(JsonValue::Object(map))
    }
}
