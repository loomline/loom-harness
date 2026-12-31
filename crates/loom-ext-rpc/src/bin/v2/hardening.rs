//! Fixture mode exercising leased initialize/lifecycle/bus callbacks,
//! parent-cancelled inbound `service/invoke`, incremental `provider/stream_event`,
//! `ModelCallDecision::Proceed` response wrapping, and `tool_name`-only rewrites.

use std::sync::Arc;
use std::thread;

use serde_json::{Value, json};

use super::V2Shared;

pub(super) fn hardening_init_result(init_mode: &str) -> Option<Value> {
    if init_mode != "hardening" {
        return None;
    }
    Some(json!({
        "tools": [
            {
                "name": "invoke_blocking",
                "description": "Calls custom.block with caller call_id",
                "parameters": { "type": "object", "properties": {} }
            }
        ],
        "commands": [],
        "events": ["lifecycle"],
        "hooks": ["before_tool_call"],
        "middlewares": ["wrap-proceed"],
        "providers": [{ "name": "stream-ext" }],
        "bus_topics": ["demo/ping"],
        "protocol_version": 1,
        "api_version": 1
    }))
}

pub(super) fn handle_initialize(
    shared: &Arc<V2Shared>,
    init_mode: &str,
    id: &Value,
    params: &Value,
) -> bool {
    if init_mode != "hardening" {
        return false;
    }
    let result = hardening_init_result(init_mode).expect("checked");
    let call_id = params.get("call_id").cloned();
    let lease = params.get("call_lease").cloned();
    let shared_clone = Arc::clone(shared);
    let id = id.clone();
    thread::spawn(move || {
        let mut invoke_params = json!({
            "service": "custom",
            "method": "init_ping",
            "params": { "phase": "initialize" },
            "call_lease": lease,
        });
        if let (Some(cid), Some(obj)) = (call_id, invoke_params.as_object_mut()) {
            obj.insert("call_id".to_string(), cid);
        }
        match shared_clone.invoke_host("service/invoke", invoke_params) {
            Ok(resp) => {
                if let Some(err) = resp.get("error") {
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("service/invoke failed");
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32001);
                    shared_clone.respond_error(&id, code, message);
                } else {
                    shared_clone.respond_result(&id, result);
                }
            }
            Err(err) => shared_clone.respond_error(&id, -32001, &err),
        }
    });
    true
}

pub(super) fn handle_tool_call(shared: &Arc<V2Shared>, id: &Value, params: &Value) -> bool {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    if name != "invoke_blocking" {
        return false;
    }
    let call_id = params.get("call_id").cloned().unwrap_or(Value::Null);
    let lease = params.get("call_lease").cloned();
    let shared_clone = Arc::clone(shared);
    let id = id.clone();
    thread::spawn(move || {
        let res = shared_clone.invoke_host(
            "service/invoke",
            json!({
                "service": "custom",
                "method": "block",
                "params": {},
                "call_id": call_id,
                "call_lease": lease,
            }),
        );
        match res {
            Ok(val) => shared_clone.respond_result(&id, json!({ "content": val.to_string() })),
            Err(err) => {
                shared_clone.respond_result(&id, json!({ "content": err, "is_error": true }))
            }
        }
    });
    true
}

pub(super) fn handle_hook_call(shared: &Arc<V2Shared>, id: &Value, params: &Value) -> bool {
    let hook = params.get("hook").and_then(Value::as_str).unwrap_or("");
    if hook != "before_tool_call" {
        return false;
    }
    let tool_name = params
        .get("payload")
        .and_then(|p| p.get("tool_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if tool_name == "hook_blocking" {
        let call_id = params.get("call_id").cloned().unwrap_or(Value::Null);
        let lease = params.get("call_lease").cloned();
        let shared_clone = Arc::clone(shared);
        let id = id.clone();
        thread::spawn(move || {
            let res = shared_clone.invoke_host(
                "service/invoke",
                json!({
                    "service": "custom",
                    "method": "block",
                    "params": {},
                    "call_id": call_id,
                    "call_lease": lease,
                }),
            );
            match res {
                Ok(_) => shared_clone.respond_result(&id, json!({ "decision": "continue" })),
                Err(err) => shared_clone.respond_error(&id, -32001, &err),
            }
        });
        return true;
    }
    if tool_name != "rename_only_target" {
        return false;
    }
    shared.respond_result(
        id,
        json!({
            "decision": "continue",
            "tool_name": "renamed_target"
        }),
    );
    true
}

pub(super) fn handle_middleware_model_call(shared: &V2Shared, id: &Value, params: &Value) -> bool {
    let mw_id = params
        .get("middleware_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if mw_id != "wrap-proceed" {
        return false;
    }
    shared.respond_result(
        id,
        json!({
            "action": "short_circuit",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "wrapped-via-proceed" }]
            }
        }),
    );
    true
}

pub(super) fn handle_provider_stream(shared: &Arc<V2Shared>, id: &Value, params: &Value) -> bool {
    let provider = params.get("provider").and_then(Value::as_str).unwrap_or("");
    if provider != "stream-ext" {
        return false;
    }
    let call_id = params.get("call_id").cloned().unwrap_or(Value::Null);
    let lease = params.get("call_lease").cloned();
    let shared_clone = Arc::clone(shared);
    let id = id.clone();
    thread::spawn(move || {
        shared_clone.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "provider/stream_event",
            "params": {
                "call_id": call_id,
                "event": { "type": "text_delta", "index": 0, "delta": "first-" }
            }
        }));
        // Wait for host gate before sending trailing events and final ack so
        // the test proves incremental events arrive BEFORE `provider/stream` returns.
        let _ = shared_clone.invoke_host(
            "service/invoke",
            json!({
                "service": "custom",
                "method": "release_stream",
                "params": {},
                "call_id": call_id,
                "call_lease": lease,
            }),
        );
        shared_clone.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "provider/stream_event",
            "params": {
                "call_id": call_id,
                "event": { "type": "text_delta", "index": 0, "delta": "second" }
            }
        }));
        shared_clone.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "provider/stream_event",
            "params": {
                "call_id": call_id,
                "event": { "type": "block_end", "index": 0 }
            }
        }));
        shared_clone.respond_result(&id, json!({ "done": true }));
    });
    true
}

pub(super) fn handle_notification(
    shared: &Arc<V2Shared>,
    init_mode: &str,
    method: &str,
    params: &Value,
) -> bool {
    if init_mode != "hardening" {
        return false;
    }
    let (service_method, phase) = match method {
        "lifecycle/notify" => ("lifecycle_ping", "lifecycle"),
        "bus/deliver" => ("bus_ping", "bus"),
        _ => return false,
    };
    let call_id = params.get("call_id").cloned();
    let lease = params.get("call_lease").cloned();
    let shared_clone = Arc::clone(shared);
    thread::spawn(move || {
        let mut invoke = json!({
            "service": "custom",
            "method": service_method,
            "params": { "phase": phase },
        });
        if let Some(obj) = invoke.as_object_mut() {
            if let Some(cid) = call_id {
                obj.insert("call_id".to_string(), cid);
            }
            if let Some(l) = lease {
                obj.insert("call_lease".to_string(), l);
            }
        }
        let _ = shared_clone.invoke_host("service/invoke", invoke);
    });
    true
}
