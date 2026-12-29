//! Live generation lifecycle and bus dispatch for [`LuaRuntimeAdapter`](super::LuaRuntimeAdapter).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, BusEnvelope, CallLease, ExtensionContributionSet,
    ExtensionLoadError, LifecycleEvent, SERVICE_INPUT_ADMISSION, ServiceCall, ServiceError,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::convert::LuaReply;
use crate::isolated::bridge::scope_to_lua_json;
use crate::isolated::lua_api::IsolatedLifecycleKind;

use super::{LoadedVmHandlers, RUNTIME_KIND};

/// Live generation managed by [`super::LuaRuntimeAdapter`].
pub struct LuaAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    vms: Vec<LoadedVmHandlers>,
    generation_leases: Mutex<BTreeMap<String, CallLease>>,
}

impl LuaAdapterGeneration {
    pub(super) fn new(
        generation: u64,
        contributions: ExtensionContributionSet,
        load_errors: Vec<ExtensionLoadError>,
        vms: Vec<LoadedVmHandlers>,
    ) -> Self {
        Self {
            generation,
            contributions,
            load_errors,
            vms,
            generation_leases: Mutex::new(BTreeMap::new()),
        }
    }

    fn resolve_lease(
        &self,
        extension_id: &str,
        explicit: Option<&BTreeMap<String, CallLease>>,
    ) -> Option<CallLease> {
        if let Some(map) = explicit {
            return map.get(extension_id).cloned();
        }
        self.generation_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(extension_id)
            .cloned()
    }
}

#[async_trait]
impl AdapterGeneration for LuaAdapterGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
    }

    fn set_active_scope(&self, scope: AbiExecutionScope) {
        for entry in &self.vms {
            entry.vm.set_active_scope(scope.clone());
        }
    }

    fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let mut set = ExtensionContributionSet::new();
        for entry in &self.vms {
            set.push(entry.build_contribution(Some(scope.clone())));
        }
        set
    }

    fn with_call_lease(
        &self,
        scope: AbiExecutionScope,
        lease: CallLease,
    ) -> ExtensionContributionSet {
        let mut set = ExtensionContributionSet::new();
        for entry in &self.vms {
            set.push(entry.build_contribution_with_lease(Some(scope.clone()), Some(lease.clone())));
        }
        set
    }

    fn with_call_leases(
        &self,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> ExtensionContributionSet {
        let mut set = ExtensionContributionSet::new();
        for entry in &self.vms {
            let lease = leases.get(&entry.extension_id).cloned();
            set.push(entry.build_contribution_with_lease(Some(scope.clone()), lease));
        }
        set
    }

    fn set_generation_leases(&self, leases: &BTreeMap<String, CallLease>) {
        *self
            .generation_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = leases.clone();
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        let mut errors = Vec::new();
        for entry in &self.vms {
            for message in entry.vm.take_runtime_errors() {
                errors.push(ExtensionLoadError::new(
                    &entry.extension_id,
                    RUNTIME_KIND,
                    message,
                ));
            }
        }
        errors
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        self.dispatch_lifecycle_inner(event, scope, None).await
    }

    async fn dispatch_lifecycle_with_leases(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.dispatch_lifecycle_inner(event, scope, Some(leases))
            .await
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        self.dispatch_bus_inner(envelope, None).await
    }

    async fn dispatch_bus_with_leases(
        &self,
        envelope: BusEnvelope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.dispatch_bus_inner(envelope, Some(leases)).await
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        for entry in &self.vms {
            entry.vm.shutdown(grace).await;
        }
        Ok(())
    }
}

impl LuaAdapterGeneration {
    async fn dispatch_lifecycle_inner(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: Option<&BTreeMap<String, CallLease>>,
    ) -> Result<(), LoomError> {
        let (kind, base_payload) = lifecycle_to_payload(&event);
        let clear_ephemeral = matches!(
            event,
            LifecycleEvent::SessionStart {
                reason: loom_ext::abi::SessionStartReason::Switch,
                ..
            }
        );
        for entry in &self.vms {
            let lease = self.resolve_lease(&entry.extension_id, leases);
            if clear_ephemeral {
                let _ = entry.vm.clear_ephemeral();
            }
            for (registered_kind, event_name, key) in &entry.lifecycle {
                if *registered_kind != kind {
                    continue;
                }
                let mut payload = base_payload.clone();
                if let JsonValue::Object(map) = &mut payload {
                    map.insert("type".to_string(), json!(event_name));
                    apply_scope_payload(map, &scope);
                }
                if kind == IsolatedLifecycleKind::ExtensionInputResult {
                    if let Err(error) =
                        entry
                            .vm
                            .enqueue_invoke(key.clone(), payload, scope.clone(), lease.clone())
                    {
                        entry
                            .vm
                            .record_error(format!("lifecycle:{event_name}: {error}"));
                    }
                    continue;
                }
                match entry
                    .vm
                    .invoke_with_lease(
                        key.clone(),
                        payload,
                        scope.clone(),
                        lease.clone(),
                        entry.vm.child_cancel(),
                    )
                    .await
                {
                    Ok(reply) if kind == IsolatedLifecycleKind::AgentSettled => {
                        if let Err(err) = forward_settled_continue(
                            entry,
                            self.generation,
                            &scope,
                            lease.clone(),
                            reply,
                        )
                        .await
                        {
                            entry.vm.record_error(format!("hook:{event_name}: {err}"));
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        entry
                            .vm
                            .record_error(format!("lifecycle:{event_name}: {error}"));
                    }
                }
            }
        }
        Ok(())
    }

    async fn dispatch_bus_inner(
        &self,
        envelope: BusEnvelope,
        leases: Option<&BTreeMap<String, CallLease>>,
    ) -> Result<(), LoomError> {
        let mut payload = Map::new();
        apply_scope_payload(&mut payload, &envelope.scope);
        payload.insert("type".to_string(), json!("bus"));
        payload.insert("topic".to_string(), json!(envelope.topic));
        payload.insert("payload".to_string(), envelope.payload);
        payload.insert("sender".to_string(), json!(envelope.sender));
        payload.insert("generation".to_string(), json!(envelope.generation));
        let payload = JsonValue::Object(payload);
        for entry in &self.vms {
            let lease = self.resolve_lease(&entry.extension_id, leases);
            for (topic, key) in &entry.bus {
                if topic != &envelope.topic {
                    continue;
                }
                if let Err(error) = entry
                    .vm
                    .invoke_with_lease(
                        key.clone(),
                        payload.clone(),
                        envelope.scope.clone(),
                        lease.clone(),
                        entry.vm.child_cancel(),
                    )
                    .await
                {
                    entry.vm.record_error(format!("hook:bus:{topic}: {error}"));
                }
            }
        }
        Ok(())
    }
}

async fn forward_settled_continue(
    entry: &LoadedVmHandlers,
    generation: u64,
    scope: &AbiExecutionScope,
    entry_lease: Option<CallLease>,
    reply: LuaReply,
) -> Result<(), String> {
    if reply.is_pass() {
        return Ok(());
    }
    let LuaReply::Table(JsonValue::Object(map)) = reply else {
        return Err(format!(
            "invalid agent_settled decision: expected table or nil, got {}",
            reply.type_name()
        ));
    };
    let action = map
        .get("action")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "missing required field `action` in agent_settled decision".to_string())?;
    if action != "continue" {
        return Err(format!(
            "invalid agent_settled `action` value `{action}`: expected continue"
        ));
    }
    let input = map
        .get("input")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| {
            "missing required table field `input` in agent_settled decision".to_string()
        })?;
    let router = entry.vm.router();
    if !router.supports_service(SERVICE_INPUT_ADMISSION) {
        return Ok(());
    }
    let key = input
        .get("idempotency_key")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if key.is_empty() {
        emit_settled_refusal(
            entry,
            scope,
            entry_lease,
            "",
            loom_ext::abi::InputRefusal::Terminal(loom_ext::abi::TerminalRefusal::InvalidInput),
        );
        return Ok(());
    }
    let mut params = input.clone();
    params
        .entry("trigger".to_string())
        .or_insert_with(|| json!("agent_settled"));
    params
        .entry("delivery".to_string())
        .or_insert_with(|| json!("start_if_idle"));
    let mut params_value = JsonValue::Object(params);
    crate::isolated::bridge_ctx::normalize_input_request_params(&mut params_value);
    let call = ServiceCall {
        extension_id: entry.extension_id.clone(),
        generation,
        scope: scope.clone(),
        cancel: CancellationToken::new(),
        service: SERVICE_INPUT_ADMISSION.to_string(),
        method: "request_input".to_string(),
        params: params_value,
        lease: entry_lease.clone(),
    };
    match router.invoke(call).await {
        Ok(_) => Ok(()),
        Err(ServiceError::CapabilityDenied { .. }) => {
            emit_settled_refusal(
                entry,
                scope,
                entry_lease,
                &key,
                loom_ext::abi::InputRefusal::Terminal(
                    loom_ext::abi::TerminalRefusal::CapabilityDenied,
                ),
            );
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn emit_settled_refusal(
    entry: &LoadedVmHandlers,
    scope: &AbiExecutionScope,
    lease: Option<CallLease>,
    request_id: &str,
    refusal: loom_ext::abi::InputRefusal,
) {
    let event = LifecycleEvent::ExtensionInputResult {
        request_id: request_id.to_string(),
        outcome: loom_ext::abi::InputOutcome::Refused(refusal),
        detail: None,
    };
    let (_, base_payload) = lifecycle_to_payload(&event);
    for (kind, event_name, key) in &entry.lifecycle {
        if *kind != IsolatedLifecycleKind::ExtensionInputResult {
            continue;
        }
        let mut payload = base_payload.clone();
        if let JsonValue::Object(map) = &mut payload {
            map.insert("type".to_string(), json!(event_name));
            apply_scope_payload(map, scope);
        }
        if let Err(error) =
            entry
                .vm
                .enqueue_invoke(key.clone(), payload, scope.clone(), lease.clone())
        {
            entry
                .vm
                .record_error(format!("lifecycle:{event_name}: {error}"));
        }
    }
}

fn apply_scope_payload(map: &mut Map<String, JsonValue>, scope: &AbiExecutionScope) {
    let scope_value = scope_to_lua_json(scope);
    if let Some(scope_map) = scope_value.as_object() {
        for (key, value) in scope_map {
            if !map.contains_key(key) {
                map.insert(key.clone(), value.clone());
            }
        }
    }
    map.insert("scope".to_string(), scope_value);
}

fn lifecycle_to_payload(event: &LifecycleEvent) -> (IsolatedLifecycleKind, JsonValue) {
    match event {
        LifecycleEvent::SessionStart { reason, session_id } => (
            IsolatedLifecycleKind::SessionStart,
            json!({ "reason": reason, "session_id": session_id }),
        ),
        LifecycleEvent::SessionShutdown { reason } => (
            IsolatedLifecycleKind::SessionShutdown,
            json!({ "reason": reason }),
        ),
        LifecycleEvent::SessionForked { new_session_id } => (
            IsolatedLifecycleKind::SessionForked,
            json!({ "new_session_id": new_session_id }),
        ),
        LifecycleEvent::SessionTreeNavigated { leaf_id } => (
            IsolatedLifecycleKind::SessionTreeNavigated,
            json!({ "leaf_id": leaf_id }),
        ),
        LifecycleEvent::AgentStart => (IsolatedLifecycleKind::AgentStart, json!({})),
        LifecycleEvent::AgentEnd { reason } => {
            (IsolatedLifecycleKind::AgentEnd, json!({ "reason": reason }))
        }
        LifecycleEvent::TurnStart { turn } => {
            (IsolatedLifecycleKind::TurnStart, json!({ "turn": turn }))
        }
        LifecycleEvent::TurnEnd { turn } => {
            (IsolatedLifecycleKind::TurnEnd, json!({ "turn": turn }))
        }
        LifecycleEvent::ModelCallStart { model } => (
            IsolatedLifecycleKind::ModelCallStart,
            json!({ "model": model }),
        ),
        LifecycleEvent::ModelCallEnd { message } => (
            IsolatedLifecycleKind::ModelCallEnd,
            json!({ "message": message }),
        ),
        LifecycleEvent::ToolCallStart {
            tool_call_id,
            tool_name,
            arguments,
        } => (
            IsolatedLifecycleKind::ToolCallStart,
            json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "arguments": arguments,
            }),
        ),
        LifecycleEvent::ToolCallEnd {
            tool_call_id,
            tool_name,
            is_error,
        } => (
            IsolatedLifecycleKind::ToolCallEnd,
            json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "is_error": is_error,
            }),
        ),
        LifecycleEvent::SystemPromptAssembled { prompt } => (
            IsolatedLifecycleKind::SystemPromptAssembled,
            json!({ "prompt": prompt }),
        ),
        LifecycleEvent::AgentSettled {
            branch,
            reason,
            error,
        } => (
            IsolatedLifecycleKind::AgentSettled,
            json!({ "branch": branch, "reason": reason, "error": error }),
        ),
        LifecycleEvent::ExtensionInputResult {
            request_id,
            outcome,
            detail,
        } => {
            let outcome_str = match outcome {
                loom_ext::abi::InputOutcome::Admitted { delivery } => match delivery {
                    loom_ext::abi::InputDelivery::StartIfIdle => "started",
                    loom_ext::abi::InputDelivery::Queue => "queued",
                    loom_ext::abi::InputDelivery::Steer => "steered",
                },
                loom_ext::abi::InputOutcome::Refused(_) => "refused",
            };
            let reason = match outcome {
                loom_ext::abi::InputOutcome::Admitted { .. } => None,
                loom_ext::abi::InputOutcome::Refused(refusal) => match refusal {
                    loom_ext::abi::InputRefusal::Transient(r) => serde_json::to_value(r).ok(),
                    loom_ext::abi::InputRefusal::Terminal(r) => serde_json::to_value(r).ok(),
                },
            };
            let mut payload = json!({
                "request_id": request_id,
                "outcome": outcome_str,
                "outcome_detail": outcome,
                "detail": detail,
            });
            if let Some(reason) = reason {
                payload["reason"] = reason;
            }
            (IsolatedLifecycleKind::ExtensionInputResult, payload)
        }
        LifecycleEvent::ModelComplete {
            job_id,
            purpose,
            status,
            result,
            error,
        } => (
            IsolatedLifecycleKind::ModelComplete,
            json!({
                "job_id": job_id,
                "purpose": purpose,
                "status": status,
                "result": result,
                "error": error,
            }),
        ),
        LifecycleEvent::SubagentSpawned {
            child_session_id,
            parent_session_id,
            definition,
            depth,
        } => (
            IsolatedLifecycleKind::SubagentSpawned,
            json!({
                "child_session_id": child_session_id,
                "parent_session_id": parent_session_id,
                "definition": definition,
                "depth": depth,
            }),
        ),
        LifecycleEvent::SubagentProgress {
            child_session_id,
            phase,
            detail,
        } => (
            IsolatedLifecycleKind::SubagentProgress,
            json!({
                "child_session_id": child_session_id,
                "phase": phase,
                "detail": detail,
            }),
        ),
        LifecycleEvent::SubagentEnded {
            child_session_id,
            parent_session_id,
            state,
            pause_reason,
        } => (
            IsolatedLifecycleKind::SubagentEnded,
            json!({
                "child_session_id": child_session_id,
                "parent_session_id": parent_session_id,
                "state": state,
                "pause_reason": pause_reason,
            }),
        ),
        LifecycleEvent::BoardPosted {
            board_id,
            seq,
            sender,
            mentions,
        } => (
            IsolatedLifecycleKind::BoardPosted,
            json!({
                "board_id": board_id,
                "seq": seq,
                "sender": sender,
                "mentions": mentions,
            }),
        ),
        LifecycleEvent::TimerFired {
            timer_id,
            tag,
            payload,
        } => (
            IsolatedLifecycleKind::TimerFired,
            json!({
                "timer_id": timer_id,
                "tag": tag,
                "payload": payload,
            }),
        ),
        LifecycleEvent::TaskSpawned { task_id } => (
            IsolatedLifecycleKind::TaskSpawned,
            json!({ "task_id": task_id }),
        ),
        LifecycleEvent::TaskProgress { task_id, detail } => (
            IsolatedLifecycleKind::TaskProgress,
            json!({ "task_id": task_id, "detail": detail }),
        ),
        LifecycleEvent::TaskEnded { task_id, status } => (
            IsolatedLifecycleKind::TaskEnded,
            json!({ "task_id": task_id, "status": status }),
        ),
        LifecycleEvent::Custom { name, payload } => (
            IsolatedLifecycleKind::Custom,
            json!({ "name": name, "payload": payload }),
        ),
    }
}
