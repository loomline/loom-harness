//! Parity-mode handlers for `loom-rpc-fixture --v2 --v2-init-mode parity`.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{CANCELLED_CODE, CancelSignal, V2Shared};

pub(super) fn parity_init_result(init_mode: &str) -> Option<Value> {
    match init_mode {
        "settle-complete" => Some(json!({
            "tools": [],
            "commands": [{ "name": "deploy", "description": "Deploy", "has_completions": true }],
            "hooks": [{ "point": "before_settle", "handler_id": "bs-1" }],
            "protocol_version": 1,
            "api_version": 1
        })),
        "settle-blank-reason" => Some(json!({
            "tools": [],
            "commands": [],
            "hooks": [{ "point": "before_settle", "handler_id": "bs-blank" }],
            "protocol_version": 1,
            "api_version": 1
        })),
        "unsupported-mw-point" => Some(json!({
            "tools": [],
            "commands": [],
            "middlewares": [{ "id": "bad-mw", "points": ["bogus_point"] }],
            "protocol_version": 1,
            "api_version": 1
        })),
        "provider-only" => Some(json!({
            "tools": [],
            "commands": [],
            "providers": [{ "name": "rpc-only-prov", "catalog_models": [{ "id": "m1", "provider": "rpc-only-prov" }] }],
            "protocol_version": 1,
            "api_version": 1
        })),
        "full-contributions" => Some(json!({
            "tools": [],
            "commands": [],
            "hooks": [
                { "point": "transform_input", "handler_id": "ti-1", "stage": -10, "once": false, "timeout_ms": 1500 },
                { "point": "claim_input", "handler_id": "ci-1", "stage": 5, "once": true, "timeout_ms": 2000 },
                { "point": "request_context", "handler_id": "rc-1" },
                { "point": "convert_to_llm", "handler_id": "ctl-1" },
                { "point": "after_provider_response", "handler_id": "apr-1" },
                { "point": "before_settle", "handler_id": "bs-1" },
                { "point": "compact_before", "handler_id": "cb-1" },
                { "point": "compact_summary", "handler_id": "cs-1" },
                { "point": "thinking_select", "handler_id": "ts-1" },
                { "point": "on_event", "handler_id": "oe-1" }
            ],
            "middlewares": [{ "id": "full-mw", "points": ["model_call", "tool_call", "compaction", "system_prompt"] }],
            "providers": [{ "name": "rpc-prov", "catalog_models": [{ "id": "rpc-model", "provider": "rpc-prov" }] }],
            "subagents": [{ "name": "rpc-sub", "description": "RPC subagent" }],
            "session_mutations": ["session_before_fork"],
            "compaction_handler": true,
            "rpc_methods": [{ "method": "echo_rpc" }],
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
                { "point": "before_tool_call", "handler_id": "btc-1", "stage": -20, "once": false, "timeout_ms": 2500 },
                { "point": "after_tool_call", "handler_id": "atc-1", "stage": 10, "once": false, "timeout_ms": 2500 },
                { "point": "before_provider_request", "handler_id": "bpr-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "claim_input", "handler_id": "ci-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "on_turn_end", "handler_id": "ote-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "before_settle", "handler_id": "bs-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "compact_before", "handler_id": "cb-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "compact_summary", "handler_id": "cs-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "model_select", "handler_id": "ms-1", "stage": 0, "once": false, "timeout_ms": 2500 },
                { "point": "tool_loadout", "handler_id": "tl-1", "stage": 0, "once": false, "timeout_ms": 2500 }
            ],
            "middlewares": [{ "id": "parity-mw", "points": ["model_call", "tool_call", "compaction", "system_prompt"] }],
            "rpc_methods": [{ "method": "echo_rpc" }],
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
        "transform_input" => {
            let text = payload.get("input").and_then(Value::as_str).unwrap_or("");
            shared.respond_result(&id, json!({ "input": format!("{text}!") }));
            true
        }
        "claim_input" => {
            let text = payload.get("input").and_then(Value::as_str).unwrap_or("");
            let result = match text {
                "claim_handled" => json!({ "action": "handled", "message": "claimed-ack" }),
                "claim_unclaimed" => json!({ "action": "unclaimed" }),
                "malformed_claim_input" => json!({ "action": "bogus_claim" }),
                _ => json!({ "action": "unclaimed" }),
            };
            shared.respond_result(&id, result);
            true
        }
        "request_context" => {
            shared.respond_result(
                &id,
                json!([
                    {
                        "content": [{ "type": "text", "text": "rpc-ctx" }],
                        "provenance": { "source": "extension:rpc", "trust": "untrusted", "kind": "note" }
                    }
                ]),
            );
            true
        }
        "convert_to_llm" => {
            let mut msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            msgs.push(
                json!({ "role": "user", "content": [{ "type": "text", "text": "rpc-conv" }] }),
            );
            shared.respond_result(&id, json!({ "messages": msgs }));
            true
        }
        "after_provider_response" => {
            shared.respond_result(
                &id,
                json!({ "role": "assistant", "content": [{ "type": "text", "text": "rpc-after" }] }),
            );
            true
        }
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
                "typed_unavailable" => {
                    json!({ "action": "unavailable", "state": "maintenance", "reason": "read-only window" })
                }
                "abort_me" => json!({ "action": "abort_run", "reason": "fatal policy abort" }),
                "conformance_rewrite" => {
                    json!({ "action": "rewrite", "arguments": { "rewritten": true, "tool": "conformance_rewrite" } })
                }
                "typed_rewrite" => {
                    json!({ "action": "rewrite", "arguments": { "rewritten": true, "has_spec": payload.get("spec").is_some(), "has_origin": payload.get("origin").is_some(), "has_namespace": payload.get("namespace").is_some(), "has_exposure": payload.get("exposure").is_some(), "has_annotations": payload.get("annotations").is_some(), "saw_lease": params.get("call_lease").is_some() } })
                }
                "typed_ask" => json!({ "action": "ask", "reason": "confirm action" }),
                "typed_deny" => json!({ "action": "deny_to_model", "reason": "nope" }),
                "malformed_tool_before" => json!({ "action": "not_a_gate" }),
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
                "malformed_tool_after" => json!({ "action": "invalid_action" }),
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
                "malformed_model_request" => json!({ "action": "invalid_verdict" }),
                _ => return false,
            };
            shared.respond_result(&id, result);
            true
        }
        "on_turn_end" => {
            let turn = payload.get("turn").and_then(Value::as_u64).unwrap_or(0);
            if turn == 999 {
                shared.respond_result(&id, json!({ "control": "invalid_control" }));
                return true;
            }
            let control = if turn == 1 {
                "force_continue"
            } else {
                "continue"
            };
            shared.respond_result(&id, json!({ "items": [], "control": control }));
            true
        }
        "before_settle" => {
            if params.get("handler_id").and_then(Value::as_str) == Some("bs-blank") {
                shared.respond_result(
                    &id,
                    json!({ "items": [], "control": "force_continue", "reason": "   " }),
                );
                return true;
            }
            let active = payload
                .get("continuation_active")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if active {
                shared.respond_result(&id, json!(null));
            } else {
                shared.respond_result(
                    &id,
                    json!({
                        "items": [],
                        "control": "force_continue",
                        "reason": "pending verification"
                    }),
                );
            }
            true
        }
        "compact_before" => {
            let text = first_msg_text(&payload);
            let result = match text.as_str() {
                "deny_compact" => json!({ "action": "deny", "reason": "compact blocked" }),
                "malformed_compact_before" => json!({ "action": "invalid_compact" }),
                _ => json!({ "action": "continue" }),
            };
            shared.respond_result(&id, result);
            true
        }
        "compact_summary" => {
            let text = first_msg_text(&payload);
            if text == "skip_summary" {
                shared.respond_result(&id, json!(null));
            } else {
                shared.respond_result(&id, json!({ "summary": "concise-summary" }));
            }
            true
        }
        "model_select" => {
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let result = match model {
                "select_replace" => {
                    json!({ "action": "replace", "provider": "alt", "model": "alt-model" })
                }
                "select_reject" => json!({ "action": "reject", "reason": "model disallowed" }),
                "malformed_model_select" => json!({ "action": "invalid_select" }),
                _ => json!({ "action": "continue" }),
            };
            shared.respond_result(&id, result);
            true
        }
        "thinking_select" => {
            shared.respond_result(&id, json!({ "action": "replace", "model": "think-model" }));
            true
        }
        "tool_loadout" => {
            let descriptors = payload
                .get("descriptors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let first_tool = descriptors
                .first()
                .and_then(|d| d.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if first_tool == "malformed_tool_loadout" {
                shared.respond_result(&id, json!({ "unknown_patch": ["x"] }));
            } else if first_tool == "inspect_metadata" {
                let mut hide = Vec::new();
                let mut overrides = serde_json::Map::new();
                let mut disable = Vec::new();
                for desc in &descriptors {
                    let name = desc.get("name").and_then(Value::as_str).unwrap_or("");
                    let annotations = desc.get("annotations").unwrap_or(&Value::Null);
                    let has_description = desc
                        .get("description")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let has_origin = desc
                        .get("origin")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let has_groups = desc.get("groups").and_then(Value::as_array).is_some();
                    if annotations.get("file_edit_hint").and_then(Value::as_bool) == Some(true) {
                        disable.push(Value::String(name.to_string()));
                    } else if annotations.get("read_only_hint").and_then(Value::as_bool)
                        == Some(true)
                        && has_description
                        && has_origin
                        && has_groups
                    {
                        overrides.insert(
                            name.to_string(),
                            Value::String(format!(
                                "ro:{}:{}:{}",
                                desc["origin"].as_str().unwrap_or(""),
                                desc["groups"]
                                    .as_array()
                                    .and_then(|arr| arr.first())
                                    .and_then(Value::as_str)
                                    .unwrap_or(""),
                                desc["description"].as_str().unwrap_or("")
                            )),
                        );
                    }
                    if name == "hide_me" {
                        hide.push(Value::String(name.to_string()));
                    }
                }
                shared.respond_result(
                    &id,
                    json!({
                        "disable": disable,
                        "hide_declarations": hide,
                        "description_overrides": overrides,
                    }),
                );
            } else if payload.get("deny_namespace").is_some() {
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
        "on_event" => {
            shared
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(payload);
            shared.respond_result(&id, json!(null));
            true
        }
        _ => false,
    }
}

fn first_msg_text(payload: &Value) -> String {
    payload
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .and_then(|blocks| blocks.first())
        .and_then(|b| b.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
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
        "malformed_model_mw" => {
            shared.respond_result(&id, json!({ "action": "short_circuit" }));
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
        "malformed_tool_mw" => {
            shared.respond_result(&id, json!({ "action": "bogus_tool_mw" }));
        }
        _ => {
            shared.respond_result(&id, json!({ "action": "proceed" }));
        }
    }
}

pub(super) fn handle_compaction_middleware(shared: &Arc<V2Shared>, id: Value, params: Value) {
    let text = first_msg_text(&params);
    if text == "override_compact" {
        shared.respond_result(&id, json!({ "result": "mw-compacted" }));
    } else if text == "malformed_compact_mw" {
        shared.respond_result(&id, json!({ "bad": true }));
    } else {
        shared.respond_result(&id, json!(null));
    }
}

pub(super) fn handle_system_prompt_middleware(shared: &Arc<V2Shared>, id: Value, params: Value) {
    let prompt = params.get("prompt").and_then(Value::as_str).unwrap_or("");
    if prompt.contains("malformed_prompt_mw") {
        shared.respond_result(&id, json!({ "bad": true }));
        return;
    }
    let mut sections = params
        .get("sections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    sections.push(json!({
        "id": "mw-sec",
        "title": "MW",
        "body": "injected-by-mw"
    }));
    shared.respond_result(&id, json!({ "sections": sections }));
}

pub(super) fn handle_provider_stream(shared: &Arc<V2Shared>, id: Value, _params: Value) {
    shared.respond_result(
        &id,
        json!({
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "rpc-provider-reply" }]
            }
        }),
    );
}

pub(super) fn handle_session_mutation(shared: &Arc<V2Shared>, id: Value, params: Value) {
    let entry_id = params
        .get("mutation")
        .and_then(|m| m.get("from_entry_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if entry_id == "deny-me" {
        shared.respond_result(&id, json!({ "action": "veto", "reason": "vetoed-fork" }));
    } else {
        shared.respond_result(&id, json!({ "action": "continue" }));
    }
}

pub(super) fn handle_compaction_run(shared: &Arc<V2Shared>, id: Value, _params: Value) {
    shared.respond_result(
        &id,
        json!({
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "rpc-compact-done" }] }]
        }),
    );
}

pub(super) fn handle_rpc_method_parity(shared: &Arc<V2Shared>, id: &Value, params: &Value) -> bool {
    let rpc_method = params.get("method").and_then(Value::as_str).unwrap_or("");
    if rpc_method == "echo_rpc" {
        shared.respond_result(
            id,
            json!({ "echo": params.get("params").cloned().unwrap_or(Value::Null) }),
        );
        return true;
    }
    false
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
