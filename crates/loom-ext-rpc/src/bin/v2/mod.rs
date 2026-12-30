//! Bidirectional v2 mode for `loom-rpc-fixture`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod hardening;
mod parity;
mod resources;

const CANCELLED_CODE: i64 = -32800;

struct V2Config {
    init_mode: String,
    tool_mode: String,
    spawn_grandchild: bool,
    grandchild_pid_file: Option<PathBuf>,
    pid_file: Option<PathBuf>,
    ignore_shutdown: bool,
    shutdown_delay_ms: u64,
}

struct CancelSignal {
    cancelled: Mutex<bool>,
    ready: Condvar,
}

struct V2Shared {
    out: Mutex<std::io::Stdout>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    cancels: Mutex<HashMap<String, Arc<CancelSignal>>>,
    cancels_received: Mutex<Vec<String>>,
    lifecycle: Mutex<Vec<Value>>,
    bus: Mutex<Vec<Value>>,
    init_params: Mutex<Option<Value>>,
    last_hook: Mutex<Option<Value>>,
    shutdown_seen: AtomicBool,
}

impl V2Shared {
    fn send_json(&self, value: &Value) {
        if let Ok(line) = serde_json::to_string(value)
            && let Ok(mut out) = self.out.lock()
        {
            let _ = out.write_all(line.as_bytes());
            let _ = out.write_all(b"\n");
            let _ = out.flush();
        }
    }

    fn respond_result(&self, id: &Value, result: Value) {
        self.send_json(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn respond_error(&self, id: &Value, code: i64, message: &str) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }));
    }

    fn invoke_host(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|e| format!("host callback failed: {e}"))
    }
}

fn parse_v2_config(args: &[String]) -> V2Config {
    let mut cfg = V2Config {
        init_mode: std::env::var("LOOM_RPC_FIXTURE_INIT_MODE").unwrap_or_else(|_| "normal".into()),
        tool_mode: std::env::var("LOOM_RPC_FIXTURE_TOOL_MODE").unwrap_or_else(|_| "normal".into()),
        spawn_grandchild: false,
        grandchild_pid_file: None,
        pid_file: std::env::var("LOOM_RPC_FIXTURE_PID_FILE")
            .ok()
            .map(PathBuf::from),
        ignore_shutdown: false,
        shutdown_delay_ms: 0,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--init-mode" | "--v2-init-mode" => {
                if let Some(v) = iter.next() {
                    cfg.init_mode = v.clone();
                }
            }
            "--tool-mode" | "--v2-tool-mode" => {
                if let Some(v) = iter.next() {
                    cfg.tool_mode = v.clone();
                }
            }
            "--pid-file" => {
                if let Some(v) = iter.next() {
                    cfg.pid_file = Some(PathBuf::from(v));
                }
            }
            "--grandchild-pid-file" => {
                if let Some(v) = iter.next() {
                    cfg.grandchild_pid_file = Some(PathBuf::from(v));
                }
            }
            "--v2-spawn-grandchild" => cfg.spawn_grandchild = true,
            "--ignore-shutdown" => cfg.ignore_shutdown = true,
            "--shutdown-delay-ms" => {
                if let Some(v) = iter.next() {
                    cfg.shutdown_delay_ms = v.parse().unwrap_or(0);
                }
            }
            _ => {}
        }
    }
    cfg
}

fn spawn_grandchild_inheriting_stdio(pid_file: Option<&PathBuf>) -> Option<u32> {
    let mut cmd = if cfg!(unix) {
        let mut c = Command::new("sleep");
        c.arg("60");
        c
    } else {
        return None;
    };
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let child = cmd.spawn().ok()?;
    let pid = child.id();
    if let Some(path) = pid_file {
        let _ = std::fs::write(path, pid.to_string());
    }
    // Intentionally leak handle so grandchild outlives parent exit unless the
    // host kills the process group.
    std::mem::forget(child);
    Some(pid)
}

fn v2_init_result(init_mode: &str) -> Value {
    if let Some(result) = hardening::hardening_init_result(init_mode) {
        return result;
    }
    if let Some(result) = parity::parity_init_result(init_mode) {
        return result;
    }
    if let Some(result) = resources::resources_init_result(init_mode) {
        return result;
    }
    match init_mode {
        "contradictory-read-only" => {
            return json!({
                "tools": [{
                    "name": "bad_ro",
                    "description": "Contradictory read_only metadata",
                    "read_only": true,
                    "annotations": { "read_only_hint": false }
                }],
                "commands": [],
                "events": [],
                "hooks": [],
                "middlewares": [],
                "protocol_version": 1,
                "api_version": 1
            });
        }
        "read-only-tool" => {
            return json!({
                "tools": [
                    {
                        "name": "readonly_probe",
                        "description": "Read-only tool without explicit annotations",
                        "read_only": true
                    },
                    {
                        "name": "write_probe",
                        "description": "Writable tool without explicit annotations",
                        "read_only": false
                    }
                ],
                "commands": [],
                "events": []
            });
        }
        "invalid-result" => {
            return json!({ "tools": "not-an-array", "commands": [] });
        }
        "protocol-mismatch" => {
            return json!({ "tools": [], "commands": [], "protocol_version": 2 });
        }
        "api-mismatch" => {
            return json!({ "tools": [], "commands": [], "api_version": 2 });
        }
        "unsupported-hook" => {
            return json!({ "tools": [], "commands": [], "hooks": ["not_a_real_hook"] });
        }
        "invalid-tool" => {
            return json!({ "tools": [{ "name": "   " }], "commands": [] });
        }
        "invalid-command" => {
            return json!({ "tools": [], "commands": [{ "name": "   " }] });
        }
        _ => {}
    }
    json!({
        "tools": [
            {
                "name": "echo",
                "description": "Echo text",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "blocks": { "type": "boolean" }
                    },
                    "additionalProperties": true
                },
                "execution_mode": "parallel",
                "timeout_ms": 5000,
                "read_only": true,
                "concurrency_safe": true,
                "scope": "all",
                "exposure": "direct",
                "namespace": "fixture",
                "default_active": true
            },
            {
                "name": "suspend_step",
                "description": "Suspends with checkpoint on first call and completes on resume",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string" }
                    },
                    "additionalProperties": true
                },
                "execution_mode": "sequential",
                "read_only": false,
                "concurrency_safe": false,
                "scope": "all",
                "exposure": "direct",
                "namespace": "fixture",
                "default_active": true
            },
            {
                "name": "sleep",
                "description": "Sleep emitting tool/progress and honoring $/cancel",
                "parameters": {
                    "type": "object",
                    "properties": { "ms": { "type": "integer" } }
                },
                "execution_mode": "parallel",
                "read_only": false,
                "concurrency_safe": true,
                "scope": "all",
                "exposure": "direct"
            },
            {
                "name": "fail",
                "description": "Return an error result",
                "parameters": { "type": "object", "properties": {} },
                "execution_mode": "sequential",
                "read_only": false,
                "concurrency_safe": false,
                "scope": "main",
                "exposure": "deferred",
                "namespace": "fixture",
                "default_active": false,
                "annotations": { "destructive_hint": true }
            },
            {
                "name": "crash",
                "description": "Exit the fixture process mid-call",
                "parameters": { "type": "object", "properties": {} },
                "execution_mode": "parallel"
            },
            {
                "name": "call_service",
                "description": "Invoke a host service via service/invoke",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "service": { "type": "string" },
                        "method": { "type": "string" },
                        "params": {},
                        "spoof_extension_id": { "type": "string" },
                        "spoof_generation": { "type": "integer" },
                        "spoof_scope": {}
                    },
                    "required": ["service", "method"]
                },
                "read_only": false
            },
            {
                "name": "spam_stderr",
                "description": "Write megabytes of newline-free bytes to stderr",
                "parameters": {
                    "type": "object",
                    "properties": { "bytes": { "type": "integer" } }
                },
                "read_only": false
            },
            {
                "name": "spawn_grandchild",
                "description": "Spawn a sleeping grandchild inheriting stdio",
                "parameters": {
                    "type": "object",
                    "properties": { "pid_file": { "type": "string" } }
                },
                "read_only": false
            }
        ],
        "commands": [
            { "name": "ping", "description": "Return pong", "output_mode": "display" },
            { "name": "lifecycle", "description": "Return received lifecycle events" },
            { "name": "bus", "description": "Return received bus envelopes" },
            { "name": "init_info", "description": "Return received initialize params" },
            { "name": "cancels", "description": "Return received cancellation call ids" },
            { "name": "sleep", "description": "Sleep until cancelled" },
            { "name": "shutdown_seen", "description": "Return whether shutdown notification arrived" }
        ],
        "events": ["session_start"],
        "hooks": [
            "before_tool_call",
            "after_tool_call",
            "on_system_prompt",
            "transform_context",
            "before_provider_request",
            "model_select",
            "tool_loadout",
            "provider_headers"
        ],
        "middlewares": ["v2-mw"],
        "bus_topics": ["test.topic"],
        "custom_slots": {
            "badges": [{ "label": "v2" }]
        },
        "rpc_methods": [
            { "method": "ping" }
        ],
        "protocol_version": 1,
        "api_version": 1
    })
}

pub(crate) fn run(args: &[String]) {
    let config = parse_v2_config(args);
    if let Some(path) = &config.pid_file {
        let _ = std::fs::write(path, std::process::id().to_string());
    }
    if config.init_mode == "exit" {
        std::process::exit(3);
    }
    if config.spawn_grandchild {
        let _ = spawn_grandchild_inheriting_stdio(config.grandchild_pid_file.as_ref());
    }
    let shared = Arc::new(V2Shared {
        out: Mutex::new(std::io::stdout()),
        next_id: AtomicU64::new(10_000),
        pending: Mutex::new(HashMap::new()),
        cancels: Mutex::new(HashMap::new()),
        cancels_received: Mutex::new(Vec::new()),
        lifecycle: Mutex::new(Vec::new()),
        bus: Mutex::new(Vec::new()),
        init_params: Mutex::new(None),
        last_hook: Mutex::new(None),
        shutdown_seen: AtomicBool::new(false),
    });

    let stdin = std::io::stdin();
    let reader = BufReader::new(stdin.lock());
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        // Route incoming responses to pending plugin -> host callbacks.
        if !obj.contains_key("method") {
            if let Some(id) = obj.get("id").and_then(Value::as_u64) {
                let sender = shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                if let Some(tx) = sender {
                    let _ = tx.send(value);
                }
            }
            continue;
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = obj.get("id").cloned();
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        match id {
            Some(id) => handle_request(Arc::clone(&shared), &config, id, method, params),
            None => handle_notification(&shared, &config.init_mode, method, params),
        }
    }
    if config.ignore_shutdown {
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    }
    if config.shutdown_delay_ms > 0 {
        thread::sleep(Duration::from_millis(config.shutdown_delay_ms));
    }
}

fn handle_request(
    shared: Arc<V2Shared>,
    config: &V2Config,
    id: Value,
    method: &str,
    params: Value,
) {
    match method {
        "initialize" => {
            *shared.init_params.lock().unwrap_or_else(|e| e.into_inner()) = Some(params.clone());
            match config.init_mode.as_str() {
                "fail" => shared.respond_error(&id, -32000, "init failed"),
                "hang" => {}
                "malformed" => {
                    if let Ok(mut out) = shared.out.lock() {
                        let _ = out.write_all(b"this is not json\n");
                        let _ = out.flush();
                    }
                }
                _ => {
                    if !hardening::handle_initialize(&shared, &config.init_mode, &id, &params) {
                        let result = v2_init_result(&config.init_mode);
                        shared.respond_result(&id, result);
                    }
                }
            }
        }
        "tool/call" => {
            if hardening::handle_tool_call(&shared, &id, &params) {
                return;
            }
            let tool_mode = config.tool_mode.clone();
            thread::spawn(move || handle_tool_call(shared, &tool_mode, id, params));
        }
        "command/call" => handle_command_call(shared, id, params),
        "command/complete" => {
            let prefix = params.get("prefix").and_then(Value::as_str).unwrap_or("");
            let items = if prefix == "many" {
                (0..70)
                    .map(|i| {
                        json!({
                            "id": format!("rpc-{i}"),
                            "label": "a".repeat(320),
                            "insert_text": format!("v-{i}"),
                            "description": format!("desc-{i}"),
                        })
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![
                    json!({
                        "id": "staging",
                        "label": "staging",
                        "insert_text": "staging",
                        "description": "Staging env",
                        "disambiguator": "west",
                    }),
                    json!({
                        "id": "prod",
                        "label": "production",
                        "insert_text": "prod",
                        "description": "Prod env",
                    }),
                ]
            };
            shared.respond_result(&id, json!({ "items": items }));
        }
        "hook/call" => {
            if !hardening::handle_hook_call(&shared, &id, &params)
                && !resources::handle_resource_discovery_hook(&shared, id.clone(), params.clone())
                && !parity::handle_parity_hook(&shared, id.clone(), params.clone())
            {
                handle_hook_call(&shared, &id, params);
            }
        }
        "middleware/model_call" => {
            if !hardening::handle_middleware_model_call(&shared, &id, &params)
                && !parity::handle_model_middleware_parity(&shared, id.clone(), &params)
            {
                handle_middleware(&shared, &id, params);
            }
        }
        "middleware/tool_call" => parity::handle_tool_middleware(&shared, id, params),
        "middleware/compaction" => parity::handle_compaction_middleware(&shared, id, params),
        "middleware/system_prompt" => parity::handle_system_prompt_middleware(&shared, id, params),
        "provider/stream" => {
            if !hardening::handle_provider_stream(&shared, &id, &params) {
                parity::handle_provider_stream(&shared, id, params);
            }
        }
        "session_mutation/before" => parity::handle_session_mutation(&shared, id, params),
        "compaction/run" => parity::handle_compaction_run(&shared, id, params),
        "rpc/call" => {
            if !parity::handle_rpc_method_parity(&shared, &id, &params) {
                let rpc_method = params.get("method").and_then(Value::as_str).unwrap_or("");
                if rpc_method == "ping" {
                    shared.respond_result(
                        &id,
                        json!({ "pong": params.get("params").cloned().unwrap_or(Value::Null) }),
                    );
                } else {
                    shared.respond_error(
                        &id,
                        -32601,
                        &format!("unknown rpc method `{rpc_method}`"),
                    );
                }
            }
        }
        _ => shared.respond_error(&id, -32601, &format!("Method not found: {method}")),
    }
}

fn handle_tool_call(shared: Arc<V2Shared>, tool_mode: &str, id: Value, params: Value) {
    match tool_mode {
        "malformed" => {
            if let Ok(mut out) = shared.out.lock() {
                let _ = out.write_all(b"this is not json\n");
                let _ = out.flush();
            }
            return;
        }
        "wrong-id" => {
            // Emit a spurious unknown response id first, then fulfill the real request.
            shared.respond_result(&json!(9_999_999), json!({}));
        }
        "exit" => std::process::exit(9),
        _ => {}
    }
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("args").cloned().unwrap_or(Value::Null);
    match name {
        "echo" => {
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let content = if args.get("blocks").and_then(Value::as_bool) == Some(true) {
                json!([{ "type": "text", "text": text }])
            } else {
                Value::String(text)
            };
            shared.respond_result(
                &id,
                json!({
                    "content": content,
                    "structured_output": { "scope": params.get("scope"), "args": args }
                }),
            );
        }
        "suspend_step" => match params.get("resume").filter(|v| !v.is_null()) {
            None => {
                let target = args
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                shared.respond_result(
                    &id,
                    json!({
                        "suspend": {
                            "kind": "credential",
                            "interaction_id": format!("rpc-ix-{target}"),
                            "audience": "https://vault.example",
                            "scopes": ["read"],
                            "reason": "need vault token",
                            "checkpoint": { "phase": "auth", "target": target }
                        }
                    }),
                );
            }
            Some(resume) => {
                shared.respond_result(
                    &id,
                    json!({
                        "content": format!(
                            "resumed attempt={}",
                            resume.get("attempt").and_then(Value::as_u64).unwrap_or(0)
                        ),
                        "structured_output": { "resume": resume }
                    }),
                );
            }
        },
        "fail" => {
            shared.respond_result(
                &id,
                json!({
                    "content": "fixture failure",
                    "is_error": true,
                    "error": "fixture failure"
                }),
            );
        }
        "crash" => std::process::exit(7),
        "echo_lease" => parity::handle_echo_lease(&shared, &id, &params),
        "sleep" => {
            let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(5_000);
            let signal = Arc::new(CancelSignal {
                cancelled: Mutex::new(false),
                ready: Condvar::new(),
            });
            shared
                .cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(call_id.clone(), Arc::clone(&signal));
            let start = Instant::now();
            let deadline = start + Duration::from_millis(ms);
            let mut next_progress = start;
            loop {
                if *signal.cancelled.lock().unwrap_or_else(|e| e.into_inner()) {
                    shared.respond_error(&id, CANCELLED_CODE, "cancelled");
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    shared.respond_result(&id, json!({ "content": format!("slept {ms}ms") }));
                    break;
                }
                if now >= next_progress {
                    shared.send_json(&json!({
                        "jsonrpc": "2.0",
                        "method": "tool/progress",
                        "params": {
                            "call_id": call_id,
                            "update": {
                                "call_id": call_id,
                                "phase": "sleeping",
                                "elapsed_ms": start.elapsed().as_millis() as u64
                            }
                        }
                    }));
                    next_progress = now + Duration::from_millis(20);
                }
                let guard = signal.cancelled.lock().unwrap_or_else(|e| e.into_inner());
                let _ = signal.ready.wait_timeout(guard, Duration::from_millis(20));
            }
            shared
                .cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&call_id);
        }
        "call_service" => {
            let mut req = json!({
                "service": args.get("service").cloned().unwrap_or(Value::Null),
                "method": args.get("method").cloned().unwrap_or(Value::Null),
                "params": args.get("params").cloned().unwrap_or(Value::Null),
                "call_id": call_id,
            });
            if let Some(lease) = params.get("call_lease") {
                req["call_lease"] = lease.clone();
            }
            if let Some(override_lease) = args.get("override_lease") {
                req["call_lease"] = override_lease.clone();
            }
            if args.get("omit_call_lease").and_then(Value::as_bool) == Some(true)
                && let Some(obj) = req.as_object_mut()
            {
                obj.remove("call_lease");
            }
            if args.get("omit_call_id").and_then(Value::as_bool) == Some(true)
                && let Some(obj) = req.as_object_mut()
            {
                obj.remove("call_id");
            }
            if let Some(spoof_call_id) = args.get("spoof_call_id") {
                req["call_id"] = spoof_call_id.clone();
            }
            if let Some(ext) = args.get("spoof_extension_id") {
                req["extension_id"] = ext.clone();
            }
            if let Some(spoof_gen) = args.get("spoof_generation") {
                req["generation"] = spoof_gen.clone();
            }
            if let Some(scope) = args.get("spoof_scope") {
                req["scope"] = scope.clone();
            }
            match shared.invoke_host("service/invoke", req) {
                Ok(resp) => {
                    if let Some(err) = resp.get("error") {
                        shared.respond_result(
                            &id,
                            json!({
                                "content": err.get("message").and_then(Value::as_str).unwrap_or("service error"),
                                "is_error": true,
                                "structured_output": { "service_error": err }
                            }),
                        );
                    } else {
                        let result = resp.get("result").cloned().unwrap_or(Value::Null);
                        shared.respond_result(
                            &id,
                            json!({
                                "content": result.to_string(),
                                "structured_output": result
                            }),
                        );
                    }
                }
                Err(msg) => shared.respond_result(
                    &id,
                    json!({ "content": msg, "is_error": true, "error": msg }),
                ),
            }
        }
        "spam_stderr" => {
            let bytes = args
                .get("bytes")
                .and_then(Value::as_u64)
                .unwrap_or(4 * 1024 * 1024) as usize;
            let chunk = vec![b'X'; 64 * 1024];
            let mut remaining = bytes;
            let mut stderr = std::io::stderr();
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                let _ = stderr.write_all(&chunk[..n]);
                remaining -= n;
            }
            let _ = stderr.flush();
            shared.respond_result(
                &id,
                json!({ "content": format!("wrote {bytes} stderr bytes") }),
            );
        }
        "spawn_grandchild" => {
            let pid_file = args
                .get("pid_file")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let pid = spawn_grandchild_inheriting_stdio(pid_file.as_ref());
            shared.respond_result(
                &id,
                json!({
                    "content": format!("{pid:?}"),
                    "structured_output": { "grandchild_pid": pid }
                }),
            );
        }
        other => shared.respond_result(
            &id,
            json!({ "content": format!("unknown tool `{other}`"), "is_error": true }),
        ),
    }
}

fn handle_command_call(shared: Arc<V2Shared>, id: Value, params: Value) {
    let command = params.get("command").and_then(Value::as_str).unwrap_or("");
    let args = params.get("args").and_then(Value::as_str).unwrap_or("");
    let output = match command {
        "ping" => {
            if args.is_empty() {
                "pong".to_string()
            } else {
                format!("pong:{args}")
            }
        }
        "lifecycle" => {
            let items = shared
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
        }
        "bus" => {
            let items = shared.bus.lock().unwrap_or_else(|e| e.into_inner()).clone();
            serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
        }
        "init_info" => shared
            .init_params
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map(|v| v.to_string())
            .unwrap_or_default(),
        "cancels" => {
            let items = shared
                .cancels_received
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
        }
        "last_hook" => shared
            .last_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".into()),
        "sleep" => {
            let call_id = params
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let ms = args.trim().parse::<u64>().unwrap_or(5_000);
            let signal = Arc::new(CancelSignal {
                cancelled: Mutex::new(false),
                ready: Condvar::new(),
            });
            shared
                .cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(call_id.clone(), Arc::clone(&signal));
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(ms);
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
                    shared.respond_result(&id, json!({ "output": format!("slept {ms}ms") }));
                }
                shared
                    .cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&call_id);
            });
            return;
        }
        "shutdown_seen" => shared.shutdown_seen.load(Ordering::SeqCst).to_string(),
        other => {
            shared.respond_error(&id, -32602, &format!("unknown command `{other}`"));
            return;
        }
    };
    shared.respond_result(&id, json!({ "output": output }));
}

fn handle_hook_call(shared: &V2Shared, id: &Value, params: Value) {
    let hook = params.get("hook").and_then(Value::as_str).unwrap_or("");
    let payload = params.get("payload").cloned().unwrap_or(Value::Null);
    let result = match hook {
        "before_tool_call" => {
            let tool = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            match tool {
                "blocked" => json!({ "decision": "deny", "reason": "blocked by v2 hook" }),
                "rewrite_me" => json!({
                    "decision": "continue",
                    "tool_name": "rewritten",
                    "arguments": { "rewritten": true, "original": payload.get("arguments") }
                }),
                _ => json!({ "decision": "continue" }),
            }
        }
        "on_system_prompt" => {
            let mut sections = payload
                .get("sections")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            sections.push(json!({
                "id": "v2-hook",
                "title": "V2 Hook",
                "body": "injected"
            }));
            json!({ "sections": sections })
        }
        "provider_headers" => json!({ "headers": [["x-v2-hook", "active"]] }),
        "model_select" => json!({ "action": "continue" }),
        _ => json!({ "decision": "continue" }),
    };
    shared.respond_result(id, result);
}

fn handle_middleware(shared: &V2Shared, id: &Value, params: Value) {
    let phase = params
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("request");
    if phase == "response" {
        if let Some(mut message) = params.get("message").cloned() {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut)
                && let Some(first) = blocks.first_mut()
                && let Some(text) = first.get("text").and_then(Value::as_str)
            {
                first["text"] = Value::String(format!("{text} [mw]"));
            }
            shared.respond_result(id, json!({ "message": message }));
        } else {
            shared.respond_result(id, json!({}));
        }
        return;
    }
    let model = params
        .get("request")
        .and_then(|r| r.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let result = match model {
        "rewrite" => json!({
            "action": "rewrite",
            "request": { "model": "rewritten-model", "system": "mw-system" },
            "wrap_response": true
        }),
        "error" => json!({ "action": "error", "reason": "denied by middleware" }),
        _ => json!({ "action": "continue" }),
    };
    shared.respond_result(id, result);
}

fn handle_notification(shared: &Arc<V2Shared>, init_mode: &str, method: &str, params: Value) {
    match method {
        "$/cancel" => {
            if let Some(call_id) = params.get("call_id").and_then(Value::as_str) {
                shared
                    .cancels_received
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(call_id.to_string());
                if let Some(signal) = shared
                    .cancels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(call_id)
                    .cloned()
                {
                    *signal.cancelled.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    signal.ready.notify_all();
                }
            }
        }
        "lifecycle/notify" => {
            shared
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(params.clone());
            let _ = hardening::handle_notification(shared, init_mode, method, &params);
        }
        "bus/deliver" => {
            shared
                .bus
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(params.clone());
            let _ = hardening::handle_notification(shared, init_mode, method, &params);
        }
        "shutdown" => {
            shared.shutdown_seen.store(true, Ordering::SeqCst);
        }
        _ => {}
    }
}
