//! ABI hook adapter backed by [`RpcAsyncTransport`].

use std::collections::BTreeSet;

use async_trait::async_trait;
use loom_core::{
    AgentInput, ContextItem, ContextTransform, ErrorKind, ErrorPhase, Hook, HookEvent,
    InputClaimed, LoomError, Message, ModelParams, ModelRequest, ModelSelectionAction,
    ModelSelectionContext, PromptSection, ProviderHeaderContext, ReadonlyContext, RequestContext,
    ToolCallPayload, ToolGate, ToolLoadout, ToolResult, ToolResultAction, TurnEndAction, Verdict,
};
use loom_ext::abi::{AbiExecutionScope, CallLease, WireToolCallPayload};
use serde_json::{Value, json};

use crate::adapter::contributions_hooks_extra::{
    apply_loadout_patch, call_after_provider_response, call_before_settle, call_claim_input,
    call_compact_before, call_compact_summary, call_convert_to_llm, call_model_selection,
    call_on_event, call_request_context, call_transform_input, hook_invalid_request,
};
use crate::adapter::protocol::{HookCallParams, HookDecisionResponse};
use crate::adapter::transport::RpcAsyncTransport;

/// `loom_core::Hook` adapter bridging declared hooks over `hook/call`.
pub(crate) struct RpcAbiHook {
    transport: RpcAsyncTransport,
    supported_hooks: BTreeSet<String>,
    handler_id: Option<String>,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl RpcAbiHook {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        supported_hooks: BTreeSet<String>,
        handler_id: Option<String>,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            transport,
            supported_hooks,
            handler_id,
            bound_scope,
            bound_lease: None,
        }
    }

    pub(crate) fn with_scope_and_lease(
        &self,
        scope: AbiExecutionScope,
        lease: Option<CallLease>,
    ) -> Self {
        Self {
            transport: self.transport.clone(),
            supported_hooks: self.supported_hooks.clone(),
            handler_id: self.handler_id.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
        }
    }

    fn supports(&self, hook: &str) -> bool {
        self.supported_hooks.contains(hook)
    }

    fn next_call_id(&self, hook: &str) -> String {
        format!("rpc-abi-hook-{hook}-{}", self.transport.next_call_id())
    }

    pub(super) async fn call_hook(
        &self,
        hook: &str,
        payload: Value,
        cancel: Option<&loom_core::CancellationToken>,
        call_id_hint: Option<&str>,
    ) -> Result<Value, LoomError> {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let call_id = call_id_hint
            .filter(|id| !id.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.next_call_id(hook));
        let _scope_guard = self.transport.enter_call_scope(&call_id, &scope);
        let timeout = self.transport.request_timeout();
        let params = HookCallParams {
            call_id: call_id.clone(),
            hook: hook.to_string(),
            handler_id: self.handler_id.clone(),
            payload,
            timeout_ms: Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize hook `{hook}`: {error}"),
            )
        })?;
        self.transport
            .request("hook/call", params, timeout, cancel, Some(&call_id))
            .await
    }
}

#[async_trait]
impl Hook for RpcAbiHook {
    async fn transform_input(
        &self,
        ctx: &ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        if !self.supports("transform_input") {
            return Ok(());
        }
        call_transform_input(self, ctx, input).await
    }

    async fn claim_input(
        &self,
        ctx: &ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        if !self.supports("claim_input") {
            return Ok(None);
        }
        call_claim_input(self, ctx, input).await
    }

    async fn request_context(
        &self,
        ctx: &ReadonlyContext,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        if !self.supports("request_context") {
            return Ok(Vec::new());
        }
        call_request_context(self, ctx, context).await
    }

    async fn convert_to_llm(
        &self,
        ctx: &ReadonlyContext,
        messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        if !self.supports("convert_to_llm") {
            return Ok(());
        }
        call_convert_to_llm(self, ctx, messages).await
    }

    async fn after_provider_response(
        &self,
        ctx: &ReadonlyContext,
        message: &mut Message,
    ) -> Result<(), LoomError> {
        if !self.supports("after_provider_response") {
            return Ok(());
        }
        call_after_provider_response(self, ctx, message).await
    }

    async fn before_settle(
        &self,
        ctx: &ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        if !self.supports("before_settle") {
            return Ok(None);
        }
        call_before_settle(self, ctx, continuation_active).await
    }

    async fn compact_before(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        if !self.supports("compact_before") {
            return Ok(Verdict::Continue);
        }
        call_compact_before(self, ctx, messages).await
    }

    async fn compact_summary(
        &self,
        ctx: &ReadonlyContext,
        messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        if !self.supports("compact_summary") {
            return Ok(None);
        }
        call_compact_summary(self, ctx, messages).await
    }

    async fn on_event(&self, ctx: &ReadonlyContext, event: &HookEvent) -> Result<(), LoomError> {
        if !self.supports("on_event") {
            return Ok(());
        }
        call_on_event(self, ctx, event).await
    }
    async fn before_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if !self.supports("before_tool_call") {
            return Ok(ToolGate::Allow);
        }
        let wire = WireToolCallPayload::from_payload(call, None);
        let payload = serde_json::to_value(&wire).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize before_tool_call payload: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        let hook_call_id = format!(
            "{}-before-tool-{}",
            call.call_id,
            self.transport.next_call_id()
        );
        let value = self
            .call_hook(
                "before_tool_call",
                payload,
                Some(&call.cancel),
                Some(&hook_call_id),
            )
            .await?;
        if value.get("action").is_some() {
            let gate: ToolGate = serde_json::from_value(value).map_err(|error| {
                hook_invalid_request(
                    "before_tool_call",
                    format!("invalid before_tool_call ToolGate response: {error}"),
                )
            })?;
            if let ToolGate::Rewrite { ref arguments } = gate {
                call.arguments = arguments.clone();
            }
            return Ok(gate);
        }
        let response: HookDecisionResponse = serde_json::from_value(value).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid before_tool_call hook response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        let tool_name_rewritten = response.tool_name.is_some();
        if let Some(tool_name) = response.tool_name {
            call.tool_name = tool_name;
        }
        let rewritten_args = response.arguments.clone();
        if let Some(arguments) = response.arguments {
            call.arguments = arguments;
        }
        if response.decision == "abort_run" {
            return Ok(ToolGate::AbortRun {
                reason: response
                    .reason
                    .unwrap_or_else(|| "aborted by RPC hook".to_string()),
            });
        }
        if response.decision == "unavailable" {
            return Ok(ToolGate::Unavailable {
                state: "restricted".to_string(),
                reason: response
                    .reason
                    .unwrap_or_else(|| "tool unavailable in current state".to_string()),
            });
        }
        match parse_hook_decision(&response.decision, response.reason)? {
            Verdict::Continue => match rewritten_args {
                Some(arguments) => Ok(ToolGate::Rewrite { arguments }),
                None if tool_name_rewritten => Ok(ToolGate::Rewrite {
                    arguments: call.arguments.clone(),
                }),
                None => Ok(ToolGate::Allow),
            },
            Verdict::Deny { reason } => Ok(ToolGate::DenyToModel { reason }),
            Verdict::Ask { reason } => Ok(ToolGate::Ask { reason }),
        }
    }

    async fn after_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if !self.supports("after_tool_call") {
            return Ok(ToolResultAction::Continue);
        }
        let wire = WireToolCallPayload::from_payload(call, Some(result.clone()));
        let payload = serde_json::to_value(&wire).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize after_tool_call payload: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        let hook_call_id = format!(
            "{}-after-tool-{}",
            call.call_id,
            self.transport.next_call_id()
        );
        let value = self
            .call_hook(
                "after_tool_call",
                payload,
                Some(&call.cancel),
                Some(&hook_call_id),
            )
            .await?;
        if value.get("action").is_some() {
            let action: ToolResultAction = serde_json::from_value(value).map_err(|error| {
                hook_invalid_request(
                    "after_tool_call",
                    format!("invalid after_tool_call ToolResultAction response: {error}"),
                )
            })?;
            if let ToolResultAction::Replace(ref replacement) = action {
                *result = replacement.clone();
            }
            return Ok(action);
        }
        if let Some(reason) = value.get("block").and_then(Value::as_str) {
            return Ok(ToolResultAction::Block {
                reason: reason.to_string(),
            });
        }
        if let Some(replacement) = value.get("replace_result").filter(|v| !v.is_null()) {
            let parsed: ToolResult =
                serde_json::from_value(replacement.clone()).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid after_tool_call replacement result: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            *result = parsed.clone();
            return Ok(ToolResultAction::Replace(parsed));
        }
        Ok(ToolResultAction::Continue)
    }

    async fn on_turn_end(
        &self,
        ctx: &ReadonlyContext,
        turn: usize,
        continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        if !self.supports("on_turn_end") {
            return Ok(TurnEndAction::default());
        }
        let payload = json!({
            "turn": turn,
            "continuation_active": continuation_active,
        });
        let value = self
            .call_hook("on_turn_end", payload, Some(ctx.cancel()), None)
            .await?;
        if value.is_null() {
            return Ok(TurnEndAction::default());
        }
        let action: TurnEndAction = serde_json::from_value(value).map_err(|error| {
            hook_invalid_request(
                "on_turn_end",
                format!("invalid on_turn_end TurnEndAction response: {error}"),
            )
        })?;
        if !action.entries.is_empty() {
            loom_core::validate_boundary_entries(&action.entries)
                .map_err(|error| hook_invalid_request("on_turn_end", error))?;
        }
        Ok(action)
    }

    async fn on_system_prompt(
        &self,
        ctx: &ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        if !self.supports("on_system_prompt") {
            return Ok(());
        }
        let payload = json!({ "sections": &*sections });
        let value = self
            .call_hook("on_system_prompt", payload, Some(ctx.cancel()), None)
            .await?;
        if let Some(raw_sections) = value.get("sections") {
            let updated: Vec<PromptSection> = serde_json::from_value(raw_sections.clone())
                .map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid on_system_prompt sections: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            *sections = updated;
        }
        Ok(())
    }

    async fn transform_context(
        &self,
        ctx: &ReadonlyContext,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        if !self.supports("transform_context") {
            return Ok(());
        }
        let payload = json!({
            "messages": &*context.messages,
            "system_prompt": context.system_prompt,
            "tools": context.tools,
            "params": context.params,
        });
        let value = self
            .call_hook("transform_context", payload, Some(ctx.cancel()), None)
            .await?;
        if let Some(raw_messages) = value.get("messages") {
            let updated: Vec<Message> =
                serde_json::from_value(raw_messages.clone()).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid transform_context messages: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            *context.messages = updated;
        }
        Ok(())
    }

    async fn before_provider_request(
        &self,
        _ctx: &ReadonlyContext,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        if !self.supports("before_provider_request") {
            return Ok(Verdict::Continue);
        }
        let payload = serialize_model_request(request);
        let value = self
            .call_hook(
                "before_provider_request",
                payload,
                Some(&request.attempt.cancel),
                None,
            )
            .await?;
        if value.get("action").is_some() {
            return serde_json::from_value::<Verdict>(value).map_err(|error| {
                hook_invalid_request(
                    "before_provider_request",
                    format!("invalid before_provider_request Verdict response: {error}"),
                )
            });
        }
        let response: HookDecisionResponse = serde_json::from_value(value).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid before_provider_request hook response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        if let Some(model) = response.model {
            request.model = model;
        }
        if let Some(system) = response.system {
            request.system = Some(system);
        }
        if let Some(params) = response.params {
            request.params = serde_json::from_value::<ModelParams>(params).map_err(|error| {
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("invalid before_provider_request params: {error}"),
                )
                .with_phase(ErrorPhase::Hook)
            })?;
        }
        if let Some(messages) = response.messages {
            request.messages =
                serde_json::from_value::<Vec<Message>>(messages).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid before_provider_request messages: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
        }
        parse_hook_decision(&response.decision, response.reason)
    }

    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        if thinking {
            self.supports("thinking_select")
        } else {
            self.supports("model_select")
        }
    }

    async fn model_select(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if !self.supports("model_select") {
            return Ok(ModelSelectionAction::Continue);
        }
        call_model_selection(self, ctx, "model_select", selection).await
    }

    async fn thinking_select(
        &self,
        ctx: &ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if !self.supports("thinking_select") {
            return Ok(ModelSelectionAction::Continue);
        }
        call_model_selection(self, ctx, "thinking_select", selection).await
    }

    async fn tool_loadout(
        &self,
        ctx: &ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        if !self.supports("tool_loadout") {
            return Ok(());
        }
        let descriptors: Vec<Value> = loadout
            .descriptors()
            .iter()
            .map(|d| {
                json!({
                    "name": d.name,
                    "description": d.description,
                    "namespace": d.namespace,
                    "exposure": d.exposure,
                    "origin": d.origin.to_string(),
                    "groups": d.groups,
                    "default_active": d.default_active,
                    "read_only": d.read_only,
                    "annotations": d.annotations,
                })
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
        let payload = json!({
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
        });
        let value = self
            .call_hook("tool_loadout", payload, Some(ctx.cancel()), None)
            .await?;
        apply_loadout_patch(value, loadout)
    }

    async fn provider_headers(
        &self,
        ctx: &ReadonlyContext,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        if !self.supports("provider_headers") {
            return Ok(Vec::new());
        }
        let payload = json!({
            "provider": context.provider,
            "model": context.model,
        });
        let value = self
            .call_hook("provider_headers", payload, Some(ctx.cancel()), None)
            .await?;
        let Some(raw) = value.get("headers") else {
            return Ok(Vec::new());
        };
        serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid provider_headers hook response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })
    }
}

fn parse_hook_decision(decision: &str, reason: Option<String>) -> Result<Verdict, LoomError> {
    match decision {
        "" | "continue" => Ok(Verdict::Continue),
        "deny" => Ok(Verdict::Deny {
            reason: reason.unwrap_or_else(|| "denied by RPC hook".to_string()),
        }),
        "ask" => Ok(Verdict::Ask {
            reason: reason.unwrap_or_else(|| "approval requested by RPC hook".to_string()),
        }),
        other => Err(LoomError::new(
            ErrorKind::Upstream,
            format!("unknown hook decision `{other}`"),
        )
        .with_phase(ErrorPhase::Hook)),
    }
}

pub(super) fn serialize_model_request(request: &ModelRequest) -> Value {
    json!({
        "model": request.model,
        "system": request.system,
        "messages": request.messages,
        "tools": request.tools,
        "params": request.params,
    })
}
