//! Test fixture extension speaking the loom-ext-rpc JSON-RPC protocol.
//!
//! Uses only std and serde_json so startup is fast. Behavior can be changed
//! with CLI flags or `LOOM_RPC_FIXTURE_*` environment variables:
//! `init-mode` (`normal`, `fail`, `exit`, `hang`, `malformed`, `wrong-id`,
//! `invalid-result`, `unknown-event`, `hooks`, `invalid-tool`), `tool-mode`
//! (`normal`, `malformed`, `wrong-id`, `hang`, `exit`), `--ignore-shutdown`,
//! `--stdin-stall-ms`, `--shutdown-delay-ms`, and `--pid-file`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[path = "v2/mod.rs"]
mod v2;

const CANCELLED_CODE: i64 = -32800;

struct FixtureConfig {
    init_mode: String,
    tool_mode: String,
    ignore_shutdown: bool,
    stdin_stall_ms: u64,
    shutdown_delay_ms: u64,
    pid_file: Option<PathBuf>,
}

struct CancelSignal {
    cancelled: Mutex<bool>,
    ready: Condvar,
}

struct Shared {
    out: Arc<Mutex<std::io::Stdout>>,
    cancels: Mutex<HashMap<String, Arc<CancelSignal>>>,
    cancels_received: Mutex<Vec<String>>,
    events: Mutex<Vec<Value>>,
    initialize: Mutex<Option<Value>>,
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| !matches!(value.as_str(), "" | "0" | "false" | "no"))
        .unwrap_or(false)
}

fn env_u64(name: &str) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn parse_config() -> FixtureConfig {
    let mut config = FixtureConfig {
        init_mode: env_or("LOOM_RPC_FIXTURE_INIT_MODE", "normal"),
        tool_mode: env_or("LOOM_RPC_FIXTURE_TOOL_MODE", "normal"),
        ignore_shutdown: env_flag("LOOM_RPC_FIXTURE_IGNORE_SHUTDOWN"),
        stdin_stall_ms: env_u64("LOOM_RPC_FIXTURE_STDIN_STALL_MS"),
        shutdown_delay_ms: env_u64("LOOM_RPC_FIXTURE_SHUTDOWN_DELAY_MS"),
        pid_file: std::env::var("LOOM_RPC_FIXTURE_PID_FILE")
            .ok()
            .map(PathBuf::from),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--init-mode" => {
                if let Some(value) = args.next() {
                    config.init_mode = value;
                }
            }
            "--tool-mode" => {
                if let Some(value) = args.next() {
                    config.tool_mode = value;
                }
            }
            "--ignore-shutdown" => config.ignore_shutdown = true,
            "--stdin-stall-ms" => {
                if let Some(value) = args.next() {
                    config.stdin_stall_ms = value.parse().unwrap_or(0);
                }
            }
            "--shutdown-delay-ms" => {
                if let Some(value) = args.next() {
                    config.shutdown_delay_ms = value.parse().unwrap_or(0);
                }
            }
            "--pid-file" => {
                if let Some(value) = args.next() {
                    config.pid_file = Some(PathBuf::from(value));
                }
            }
            other => {
                if let Some(value) = other.strip_prefix("--init-mode=") {
                    config.init_mode = value.to_string();
                } else if let Some(value) = other.strip_prefix("--tool-mode=") {
                    config.tool_mode = value.to_string();
                } else if let Some(value) = other.strip_prefix("--stdin-stall-ms=") {
                    config.stdin_stall_ms = value.parse().unwrap_or(0);
                } else if let Some(value) = other.strip_prefix("--shutdown-delay-ms=") {
                    config.shutdown_delay_ms = value.parse().unwrap_or(0);
                } else if let Some(value) = other.strip_prefix("--pid-file=") {
                    config.pid_file = Some(PathBuf::from(value));
                }
            }
        }
    }
    config
}

fn send_json(out: &Arc<Mutex<std::io::Stdout>>, value: &Value) {
    if let Ok(line) = serde_json::to_string(value) {
        write_raw(out, &line);
    }
}

fn write_raw(out: &Arc<Mutex<std::io::Stdout>>, line: &str) {
    if let Ok(mut out) = out.lock() {
        let _ = out.write_all(line.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

fn respond_result(out: &Arc<Mutex<std::io::Stdout>>, id: &Value, result: Value) {
    send_json(out, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn respond_error(out: &Arc<Mutex<std::io::Stdout>>, id: &Value, code: i64, message: &str) {
    send_json(
        out,
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    );
}

fn initialize_result() -> Value {
    json!({
        "tools": [
            {
                "name": "echo",
                "description": "Echo text and arguments",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": {"type": "string"},
                        "blocks": {"type": "boolean"}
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
                "default_active": true,
                "annotations": {"read_only_hint": true}
            },
            {
                "name": "sleep",
                "description": "Sleep while emitting progress and honoring cancellation",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "ms": {"type": "integer"},
                        "ignore_cancel": {"type": "boolean"}
                    }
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
                "parameters": {"type": "object", "properties": {}},
                "execution_mode": "sequential",
                "read_only": false,
                "concurrency_safe": false,
                "scope": "main",
                "exposure": "deferred",
                "namespace": "fixture",
                "default_active": false,
                "annotations": {"destructive_hint": true}
            },
            {
                "name": "crash",
                "description": "Exit the fixture process mid-call",
                "parameters": {"type": "object", "properties": {}},
                "execution_mode": "parallel"
            }
        ],
        "commands": [
            {"name": "ping", "description": "Return pong"},
            {"name": "info", "description": "Return received initialize parameters"},
            {"name": "capabilities", "description": "Return received capability tokens"},
            {"name": "events", "description": "Return received event notifications"},
            {"name": "cancels", "description": "Return received cancellation call ids"}
        ],
        "events": ["agent_settled", "session_start", "tool_call_start", "tool_call_end"],
        "protocol_version": 1,
        "api_version": 1
    })
}

fn command_sleep_result() -> Value {
    let mut result = initialize_result();
    if let Some(commands) = result.get_mut("commands").and_then(Value::as_array_mut) {
        commands.push(json!({"name": "sleep", "description": "Sleep until cancelled"}));
    }
    result
}

fn read_only_tool_result() -> Value {
    json!({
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
    })
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let v2_enabled = raw_args.iter().any(|arg| arg == "--v2")
        || std::env::var("LOOM_RPC_MODE")
            .map(|mode| mode.eq_ignore_ascii_case("v2"))
            .unwrap_or(false);
    if v2_enabled {
        v2::run(&raw_args);
        return;
    }
    let config = parse_config();
    if let Some(path) = &config.pid_file {
        let _ = std::fs::write(path, std::process::id().to_string());
    }
    if config.init_mode == "exit" {
        std::process::exit(3);
    }
    if config.stdin_stall_ms > 0 {
        thread::sleep(Duration::from_millis(config.stdin_stall_ms));
    }
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let shared = Arc::new(Shared {
        out: Arc::clone(&out),
        cancels: Mutex::new(HashMap::new()),
        cancels_received: Mutex::new(Vec::new()),
        events: Mutex::new(Vec::new()),
        initialize: Mutex::new(None),
    });
    let stdin = std::io::stdin();
    let reader = BufReader::new(stdin.lock());
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = object.get("id").cloned();
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        match id {
            Some(id) => handle_request(&shared, &config, id, method, params),
            None => handle_notification(&shared, method, params),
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
    shared: &Arc<Shared>,
    config: &FixtureConfig,
    id: Value,
    method: &str,
    params: Value,
) {
    match method {
        "initialize" => handle_initialize(shared, config, &id, params),
        "tool/call" => handle_tool_call(shared, config, id, params),
        "command/call" => handle_command_call(shared, &id, params),
        _ => respond_error(
            &shared.out,
            &id,
            -32601,
            &format!("Method not found: {method}"),
        ),
    }
}

fn handle_initialize(shared: &Arc<Shared>, config: &FixtureConfig, id: &Value, params: Value) {
    *shared.initialize.lock().unwrap_or_else(|e| e.into_inner()) = Some(params);
    match config.init_mode.as_str() {
        "normal" => respond_result(&shared.out, id, initialize_result()),
        "fail" => respond_error(&shared.out, id, -32000, "init failed"),
        "hang" => {}
        "malformed" => write_raw(&shared.out, "this is not json"),
        "wrong-id" => respond_result(&shared.out, &json!(9_999_999), initialize_result()),
        "invalid-result" => respond_result(
            &shared.out,
            id,
            json!({"tools": "not-an-array", "commands": []}),
        ),
        "unknown-event" => respond_result(
            &shared.out,
            id,
            json!({"tools": [], "commands": [], "events": ["not_a_real_event"]}),
        ),
        "hooks" => respond_result(
            &shared.out,
            id,
            json!({"tools": [], "commands": [], "hooks": [{"name": "x"}], "events": []}),
        ),
        "invalid-tool" => respond_result(
            &shared.out,
            id,
            json!({"tools": [{"name": "   "}], "commands": [], "events": []}),
        ),
        "read-only-tool" => respond_result(&shared.out, id, read_only_tool_result()),
        "command-sleep" => respond_result(&shared.out, id, command_sleep_result()),
        "protocol-mismatch" => respond_result(
            &shared.out,
            id,
            json!({"tools": [], "commands": [], "events": [], "protocol_version": 2}),
        ),
        "api-mismatch" => respond_result(
            &shared.out,
            id,
            json!({"tools": [], "commands": [], "events": [], "api_version": 2}),
        ),
        _ => respond_result(&shared.out, id, initialize_result()),
    }
}

fn handle_tool_call(shared: &Arc<Shared>, config: &FixtureConfig, id: Value, params: Value) {
    match config.tool_mode.as_str() {
        "malformed" => {
            write_raw(&shared.out, "this is not json");
            return;
        }
        "wrong-id" => {
            respond_result(&shared.out, &json!(9_999_999), json!({}));
            return;
        }
        "hang" => return,
        "exit" => std::process::exit(9),
        _ => {}
    }
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tool_name = params
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
    match tool_name.as_str() {
        "echo" => {
            let text = arguments
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    serde_json::to_string(&arguments).unwrap_or_else(|_| "null".to_string())
                });
            let blocks = arguments
                .get("blocks")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let content = if blocks {
                json!([{"type": "text", "text": text}])
            } else {
                Value::String(text.clone())
            };
            respond_result(
                &shared.out,
                &id,
                json!({
                    "content": content,
                    "structured_output": {"text": text, "arguments": arguments}
                }),
            );
        }
        "sleep" => {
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
            thread::spawn(move || sleep_worker(shared, id, call_id, arguments, signal));
        }
        "fail" => respond_result(
            &shared.out,
            &id,
            json!({
                "content": "fixture failure",
                "is_error": true,
                "error": "fixture failure"
            }),
        ),
        "crash" => std::process::exit(7),
        other => {
            let message = format!("unknown tool `{other}`");
            respond_result(
                &shared.out,
                &id,
                json!({"content": message, "is_error": true, "error": message}),
            );
        }
    }
}

fn sleep_worker(
    shared: Arc<Shared>,
    id: Value,
    call_id: String,
    arguments: Value,
    signal: Arc<CancelSignal>,
) {
    let ms = arguments.get("ms").and_then(Value::as_u64).unwrap_or(5_000);
    let ignore_cancel = arguments
        .get("ignore_cancel")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let start = Instant::now();
    let deadline = start + Duration::from_millis(ms);
    let mut next_progress = start;
    loop {
        let cancelled = *signal
            .cancelled
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cancelled {
            if !ignore_cancel {
                send_json(
                    &shared.out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": CANCELLED_CODE, "message": "cancelled"}
                    }),
                );
            }
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            respond_result(
                &shared.out,
                &id,
                json!({
                    "content": format!("slept {ms}ms"),
                    "structured_output": {"slept_ms": ms}
                }),
            );
            break;
        }
        if now >= next_progress {
            send_json(
                &shared.out,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "progress",
                    "params": {
                        "call_id": call_id,
                        "update": {
                            "call_id": call_id,
                            "phase": "sleeping",
                            "elapsed_ms": start.elapsed().as_millis() as u64
                        }
                    }
                }),
            );
            next_progress = now + Duration::from_millis(20);
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        let guard = signal
            .cancelled
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _ = signal.ready.wait_timeout(guard, wait);
    }
    shared
        .cancels
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&call_id);
}

fn handle_command_call(shared: &Arc<Shared>, id: &Value, params: Value) {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("args").and_then(Value::as_str).unwrap_or("");
    let output = match command {
        "ping" => {
            if args.is_empty() {
                "pong".to_string()
            } else {
                format!("pong:{args}")
            }
        }
        "info" => shared
            .initialize
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .map(|params| params.to_string())
            .unwrap_or_default(),
        "capabilities" => shared
            .initialize
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .and_then(|params| params.get("capabilities").cloned())
            .map(|capabilities| capabilities.to_string())
            .unwrap_or_else(|| "[]".to_string()),
        "events" => {
            let events = shared
                .events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            serde_json::to_string(&events).unwrap_or_else(|_| "[]".to_string())
        }
        "cancels" => {
            let cancels = shared
                .cancels_received
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            serde_json::to_string(&cancels).unwrap_or_else(|_| "[]".to_string())
        }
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
                .unwrap_or_else(|error| error.into_inner())
                .insert(call_id.clone(), Arc::clone(&signal));
            let shared = Arc::clone(shared);
            let id = id.clone();
            thread::spawn(move || command_sleep_worker(shared, id, call_id, ms, signal));
            return;
        }
        other => {
            respond_error(
                &shared.out,
                id,
                -32602,
                &format!("unknown command `{other}`"),
            );
            return;
        }
    };
    respond_result(&shared.out, id, json!({ "output": output }));
}

fn command_sleep_worker(
    shared: Arc<Shared>,
    id: Value,
    call_id: String,
    ms: u64,
    signal: Arc<CancelSignal>,
) {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(ms);
    let result = loop {
        let cancelled = *signal
            .cancelled
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cancelled {
            break Err(());
        }
        if Instant::now() >= deadline {
            break Ok(format!("slept {ms}ms"));
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        let guard = signal
            .cancelled
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _ = signal.ready.wait_timeout(guard, wait);
    };
    match result {
        Ok(output) => respond_result(&shared.out, &id, json!({ "output": output })),
        Err(()) => respond_error(&shared.out, &id, CANCELLED_CODE, "cancelled"),
    }
    shared
        .cancels
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&call_id);
}

fn handle_notification(shared: &Arc<Shared>, method: &str, params: Value) {
    match method {
        "$/cancel" => {
            let Some(call_id) = params.get("call_id").and_then(Value::as_str) else {
                return;
            };
            shared
                .cancels_received
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(call_id.to_string());
            let signal = shared
                .cancels
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(call_id)
                .cloned();
            if let Some(signal) = signal {
                *signal
                    .cancelled
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = true;
                signal.ready.notify_all();
            }
        }
        "event" => {
            shared
                .events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(params);
        }
        _ => {}
    }
}
