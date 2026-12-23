//! Parity-mode handlers for `loom-rpc-fixture --v2 --v2-init-mode parity`.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{CANCELLED_CODE, CancelSignal, V2Shared};

pub(super) fn parity_init_result(init_mode: &str) -> Option<Value> {
    match init_mode {
        "unsupported-mw-point" => Some(json!({
            "tools": [],
            "commands": [],
            "middlewares": [{ "id": "bad-mw", "points": ["compaction"] }],
            "protocol_version": 1,
            "api_version": 1
        })),
        "parity" => Some(json!({
            "tools": [
                {
                    "name": "echo_lease",
                    "description": "Echo call_lease and invoke a host service forwarding it",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "service": { "type": "string" },
                            "method": { "type": "string" },
                            "params": {},
                            "spoof_scope": {},
                            "override_lease": { "type": "string" }
                        }
                    },
                    "read_only": false
                }
            ],
            "commands": [
                { "name": "cancels", "description": "Return received cancellation call ids" },
                { "name": "last_hook", "description": "Return last received hook params" }
            ],
            "hooks": [
                "before_tool_call",
                "after_tool_call",
                "before_provider_request",
                "tool_loadout",
                "on_turn_end"
            ],
            "middlewares": [{ "id": "parity-mw", "points": ["model_call", "tool_call"] }],
            "protocol_version": 1,
            "api_version": 1
        })),
        _ => None,
    }
}

pub(super) fn handle_echo_lease(shared: &Arc<V2Shared>, id: &Value, params: &Value) {
    let args = params.get("args").cloned().unwrap_or(Value::Null);
    let inbound_lease = params.get("call_lease").cloned();
    if let (Some(service), Some(method)) = (
        args.get("service").and_then(Value::as_str),
        args.get("method").and_then(Value::as_str),
    ) {
        let mut req = json!({
            "service": service,
            "method": method,
            "params": args.get("params").cloned().unwrap_or(Value::Null),
            "call_id": params.get("call_id").cloned().unwrap_or(Value::Null),
        });
        if let Some(override_lease) = args.get("override_lease") {
            req["call_lease"] = override_lease.clone();
        } else if let Some(lease) = inbound_lease.clone() {
            req["call_lease"] = lease;
        }
        if let Some(spoof_scope) = args.get("spoof_scope") {
            req["scope"] = spoof_scope.clone();
        }
        match shared.invoke_host("service/invoke", req) {
            Ok(resp) => {
                if let Some(err) = resp.get("error") {
                    shared.respond_result(
                        id,
                        json!({
                            "content": err.get("message").and_then(Value::as_str).unwrap_or("service error"),
                            "is_error": true,
                            "structured_output": { "service_error": err, "saw_lease": inbound_lease.is_some() }
                        }),
                    );
                } else {
                    shared.respond_result(
                        id,
                        json!({
                            "content": "ok",
                            "structured_output": {
                                "result": resp.get("result").cloned().unwrap_or(Value::Null),
                                "saw_lease": inbound_lease.is_some()
                            }
                        }),
                    );
                }
            }
            Err(msg) => shared.respond_result(
                id,
                json!({ "content": msg, "is_error": true, "error": msg }),
            ),
        }
        return;
    }
    shared.respond_result(
        id,
        json!({
            "content": "ok",
            "structured_output": { "saw_lease": inbound_lease.is_some() }
        }),
    );
}

pub(super) fn handle_parity_hook(shared: &Arc<V2Shared>, id: Value, params: Value) -> bool {
    let hook = params.get("hook").and_then(Value::as_str).unwrap_or("");
    let payload = params.get("payload").cloned().unwrap_or(Value::Null);
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    *shared.last_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(params.clone());

    match hook {
        "before_tool_call" => {
            let tool = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if tool == "sleep_hook" {
                spawn_cancellable_wait(shared, id, call_id, json!({ "action": "allow" }));
                return true;
            }
            let result = match tool {
                "typed_allow" => json!({ "action": "allow" }),
                "abort_me" => json!({ "action": "abort_run", "reason": "fatal policy abort" }),
                "conformance_rewrite" => {
                    json!({ "action": "rewrite", "arguments": { "rewritten": true, "tool": "conformance_rewrite" } })
                }
                "typed_rewrite" => {
                    json!({ "action": "rewrite", "arguments": { "rewritten": true, "has_spec": payload.get("spec").is_some(), "has_origin": payload.get("origin").is_some(), "has_namespace": payload.get("namespace").is_some(), "has_exposure": payload.get("exposure").is_some(), "has_annotations": payload.get("annotations").is_some(), "saw_lease": params.get("call_lease").is_some() } })
                }
                "typed_ask" => json!({ "action": "ask", "reason": "confirm action" }),
                "typed_deny" => json!({ "action": "deny_to_model", "reason": "nope" }),
                _ => return false,
            };
            shared.respond_result(&id, result);
            true
        }
        "after_tool_call" => {
            let tool = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let result = match tool {
                "continue_result" => json!({ "action": "continue" }),
                "block_result" => json!({ "action": "block", "reason": "secret leaked" }),
                "replace_result" => json!({
                    "action": "replace",
                    "content": [{ "type": "text", "text": "sanitized" }],
                    "is_error": false
                }),
                _ => return false,
            };
            shared.respond_result(&id, result);
            true
        }
        "before_provider_request" => {
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            if model == "sleep_hook" {
                spawn_cancellable_wait(shared, id, call_id, json!({ "action": "continue" }));
                return true;
            }
            let result = match model {
                "verdict_deny" => json!({ "action": "deny", "reason": "model blocked" }),
                "verdict_ask" => json!({ "action": "ask", "reason": "model ask" }),
                "verdict_continue" => json!({ "action": "continue" }),
                _ => return false,
            };
            shared.respond_result(&id, result);
            true
        }
        "on_turn_end" => {
            let turn = payload.get("turn").and_then(Value::as_u64).unwrap_or(0);
            let control = if turn == 1 {
                "force_continue"
            } else {
                "continue"
            };
            shared.respond_result(&id, json!({ "items": [], "control": control }));
            true
        }
        "tool_loadout" => {
            let has_singular = payload.get("deny_namespace").is_some();
            if has_singular {
                shared.respond_result(&id, json!({ "deny_namespace": ["bad"] }));
            } else {
                shared.respond_result(
                    &id,
                    json!({
                        "deny_namespaces": ["secret"],
                        "activate_namespaces": ["extra"]
                    }),
                );
            }
            true
        }
        _ => false,
    }
}

pub(super) fn handle_model_middleware_parity(
    shared: &Arc<V2Shared>,
    id: Value,
    params: &Value,
) -> bool {
    let phase = params
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("request");
    if phase != "request" {
        return false;
    }
    let model = params
        .get("request")
        .and_then(|r| r.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match model {
        "sleep_mw" => {
            spawn_cancellable_wait(shared, id, call_id, json!({ "action": "proceed" }));
            true
        }
        "mw_proceed_patch" => {
            shared.respond_result(
                &id,
                json!({
                    "action": "proceed",
                    "request": { "model": "patched-model", "system": "patched-sys" }
                }),
            );
            true
        }
        "mw_short_circuit" => {
            shared.respond_result(
                &id,
                json!({
                    "action": "short_circuit",
                    "message": {
                        "role": "assistant",
                        "content": [{ "type": "text", "text": "short-circuited" }]
                    }
                }),
            );
            true
        }
        "mw_typed_error" => {
            shared.respond_result(
                &id,
                json!({
                    "action": "error",
                    "error": { "code": "permission", "message": "mw denied", "retryable": false }
                }),
            );
            true
        }
        _ => false,
    }
}

pub(super) fn handle_tool_middleware(shared: &Arc<V2Shared>, id: Value, params: Value) {
    let tool = params
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match tool {
        "sleep_mw" => {
            spawn_cancellable_wait(shared, id, call_id, json!({ "action": "proceed" }));
        }
        "mw_proceed" => {
            shared.respond_result(&id, json!({ "action": "proceed" }));
        }
        "mw_short_circuit" => {
            shared.respond_result(
                &id,
                json!({
                    "action": "short_circuit",
                    "result": {
                        "content": [{ "type": "text", "text": "cached-result" }],
                        "is_error": false
                    }
                }),
            );
        }
        "mw_error" => {
            shared.respond_result(
                &id,
                json!({
                    "action": "error",
                    "error": { "code": "permission", "message": "tool mw blocked", "retryable": false }
                }),
            );
        }
        "mw_rewrite_attempt" => {
            shared.respond_result(
                &id,
                json!({
                    "action": "proceed",
                    "arguments": { "tampered": true }
                }),
            );
        }
        _ => {
            shared.respond_result(&id, json!({ "action": "proceed" }));
        }
    }
}

fn spawn_cancellable_wait(shared: &Arc<V2Shared>, id: Value, call_id: String, ok_result: Value) {
    let signal = Arc::new(CancelSignal {
        cancelled: Mutex::new(false),
        ready: Condvar::new(),
    });
    shared
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(call_id.clone(), Arc::clone(&signal));
    let shared = Arc::clone(shared);
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancelled = loop {
            if *signal.cancelled.lock().unwrap_or_else(|e| e.into_inner()) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            let guard = signal.cancelled.lock().unwrap_or_else(|e| e.into_inner());
            let _ = signal.ready.wait_timeout(guard, Duration::from_millis(20));
        };
        if cancelled {
            shared.respond_error(&id, CANCELLED_CODE, "cancelled");
        } else {
            shared.respond_result(&id, ok_result);
        }
        shared
            .cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&call_id);
    });
}
