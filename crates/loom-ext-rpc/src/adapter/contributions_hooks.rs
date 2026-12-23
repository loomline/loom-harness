//! ABI hook adapter backed by [`RpcAsyncTransport`].

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use loom_core::{
    ContextTransform, ErrorKind, ErrorPhase, Hook, LoomError, Message, ModelParams, ModelRequest,
    ModelSelectionAction, ModelSelectionContext, PromptSection, ProviderHeaderContext,
    ToolCallPayload, ToolGate, ToolLoadout, ToolResult, ToolResultAction, TurnEndAction, Verdict,
};
use loom_ext::abi::{AbiExecutionScope, CallLease, WireToolCallPayload};
use serde_json::{Value, json};

use crate::adapter::protocol::{HookCallParams, HookDecisionResponse};
use crate::adapter::transport::RpcAsyncTransport;

/// `loom_core::Hook` adapter bridging declared hooks over `hook/call`.
pub(crate) struct RpcAbiHook {
    transport: RpcAsyncTransport,
    supported_hooks: BTreeSet<String>,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: AtomicU64,
}

impl RpcAbiHook {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        supported_hooks: BTreeSet<String>,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            transport,
            supported_hooks,
            bound_scope,
            bound_lease: None,
            next_call_id: AtomicU64::new(1),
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
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: AtomicU64::new(1),
        }
    }

    fn supports(&self, hook: &str) -> bool {
        self.supported_hooks.contains(hook)
    }

    fn next_call_id(&self, hook: &str) -> String {
        format!(
            "rpc-abi-hook-{hook}-{}",
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        )
    }

    async fn call_hook(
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
    async fn before_tool_call(&self, call: &mut ToolCallPayload) -> Result<ToolGate, LoomError> {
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
        let hook_call_id = format!("{}-before-tool", call.call_id);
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
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("invalid before_tool_call ToolGate response: {error}"),
                )
                .with_phase(ErrorPhase::Hook)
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
        match parse_hook_decision(&response.decision, response.reason)? {
            Verdict::Continue => match rewritten_args {
                Some(arguments) => Ok(ToolGate::Rewrite { arguments }),
                None => Ok(ToolGate::Allow),
            },
            Verdict::Deny { reason } => Ok(ToolGate::DenyToModel { reason }),
            Verdict::Ask { reason } => Ok(ToolGate::Ask { reason }),
        }
    }

    async fn after_tool_call(
        &self,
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
        let hook_call_id = format!("{}-after-tool", call.call_id);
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
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("invalid after_tool_call ToolResultAction response: {error}"),
                )
                .with_phase(ErrorPhase::Hook)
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
        let value = self.call_hook("on_turn_end", payload, None, None).await?;
        if value.is_null() {
            return Ok(TurnEndAction::default());
        }
        serde_json::from_value(value).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid on_turn_end TurnEndAction response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })
    }

    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        if !self.supports("on_system_prompt") {
            return Ok(());
        }
        let payload = json!({ "sections": &*sections });
        let value = self
            .call_hook("on_system_prompt", payload, None, None)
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

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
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
            .call_hook("transform_context", payload, None, None)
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
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("invalid before_provider_request Verdict response: {error}"),
                )
                .with_phase(ErrorPhase::Hook)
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
        !thinking && self.supports("model_select")
    }

    async fn model_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if !self.supports("model_select") {
            return Ok(ModelSelectionAction::Continue);
        }
        let payload = json!({
            "provider": selection.provider,
            "model": selection.model,
            "params": selection.params,
            "trigger": selection.trigger,
        });
        let value = self.call_hook("model_select", payload, None, None).await?;
        let action = value
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("continue");
        match action {
            "" | "continue" => Ok(ModelSelectionAction::Continue),
            "replace" => {
                let provider = value
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let params = match value.get("params").filter(|v| !v.is_null()) {
                    Some(raw) => Some(serde_json::from_value::<ModelParams>(raw.clone()).map_err(
                        |error| {
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!("invalid model_select params: {error}"),
                            )
                            .with_phase(ErrorPhase::Hook)
                        },
                    )?),
                    None => None,
                };
                Ok(ModelSelectionAction::Replace {
                    provider,
                    model,
                    params,
                })
            }
            "reject" => {
                let reason = value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected by RPC hook")
                    .to_string();
                Ok(ModelSelectionAction::Reject(reason))
            }
            other => Err(LoomError::new(
                ErrorKind::Upstream,
                format!("unknown model_select action `{other}`"),
            )
            .with_phase(ErrorPhase::Hook)),
        }
    }

    async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        if !self.supports("tool_loadout") {
            return Ok(());
        }
        let descriptors: Vec<Value> = loadout
            .descriptors()
            .iter()
            .map(|d| {
                json!({
                    "name": d.name,
                    "namespace": d.namespace,
                    "exposure": d.exposure,
                    "read_only": d.read_only,
                    "default_active": d.default_active,
                })
            })
            .collect();
        let payload = json!({
            "descriptors": descriptors,
            "active": loadout.active_tools(),
            "active_tools": loadout.active_tools(),
            "ceiling": loadout.ceiling(),
            "denied": loadout.denied(),
            "enabled": loadout.enabled(),
        });
        let value = self.call_hook("tool_loadout", payload, None, None).await?;
        let Some(map) = value.as_object() else {
            return if value.is_null() {
                Ok(())
            } else {
                Err(LoomError::new(
                    ErrorKind::Upstream,
                    "invalid tool_loadout response: expected JSON object",
                )
                .with_phase(ErrorPhase::Hook))
            };
        };
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "allow_only" | "disable" | "enable" | "deny_namespaces" | "activate_namespaces"
            ) {
                return Err(LoomError::new(
                    ErrorKind::Upstream,
                    format!("unknown tool_loadout action `{key}`"),
                )
                .with_phase(ErrorPhase::Hook));
            }
        }
        if let Some(names) = map.get("allow_only").and_then(Value::as_array) {
            let allowed: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
            loadout.allow_only(allowed);
        }
        if let Some(names) = map.get("disable").and_then(Value::as_array) {
            for name in names.iter().filter_map(Value::as_str) {
                loadout.disable(name);
            }
        }
        if let Some(names) = map.get("enable").and_then(Value::as_array) {
            for name in names.iter().filter_map(Value::as_str) {
                loadout.enable(name);
            }
        }
        if let Some(namespaces) = map.get("deny_namespaces").and_then(Value::as_array) {
            for ns in namespaces.iter().filter_map(Value::as_str) {
                loadout.deny_namespace(ns);
            }
        }
        if let Some(namespaces) = map.get("activate_namespaces").and_then(Value::as_array) {
            for ns in namespaces.iter().filter_map(Value::as_str) {
                loadout.activate_namespace(ns);
            }
        }
        Ok(())
    }

    async fn provider_headers(
        &self,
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
            .call_hook("provider_headers", payload, None, None)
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
