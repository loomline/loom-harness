//! Static resource and `resource_discovery` hook fixture handlers for
//! `loom-rpc-fixture --v2`.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::{CANCELLED_CODE, CancelSignal, V2Shared};

pub(super) fn resources_init_result(init_mode: &str) -> Option<Value> {
    match init_mode {
        "resources-full" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "skill",
                    "name": "rpc-review",
                    "content": "# Review Instructions\nCheck every diff carefully.",
                    "description": "Review pull requests via RPC",
                    "license": "MIT",
                    "compatibility": "Requires git 2.x",
                    "metadata": {
                        "author": "rpc-team",
                        "version": "1.2"
                    },
                    "allowed-tools": ["read_file", "grep"],
                    "disable-model-invocation": false,
                    "disable-slash-command": true,
                    "virtual-resources": {
                        "references/checklist.md": "# Checklist\n- Tests\n- Types",
                        "scripts/check.sh": "echo ok"
                    },
                    "x-team": "platform"
                },
                {
                    "kind": "prompt",
                    "name": "rpc-summary",
                    "description": "Summarize the active thread",
                    "content": "Summarize: {{input}}"
                },
                {
                    "kind": "template",
                    "name": "rpc-template-alias",
                    "description": "Prompt declared with template alias",
                    "content": "Template body"
                },
                {
                    "kind": "theme",
                    "name": "rpc-ocean",
                    "description": "Ocean color theme",
                    "metadata": {
                        "palette": { "accent": "#0077cc" }
                    }
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resources-direct-metadata" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "skill",
                    "name": "direct-meta-skill",
                    "content": "Direct metadata skill body",
                    "metadata": {
                        "description": "Skill using direct metadata object",
                        "license": "Apache-2.0",
                        "compatibility": "Any OS",
                        "metadata": { "owner": "platform" },
                        "allowed-tools": "read_file grep",
                        "disable-model-invocation": true,
                        "disable-slash-command": false,
                        "virtual_resources": {
                            "references/guide.md": "# Guide"
                        }
                    }
                },
                {
                    "kind": "prompt",
                    "name": "direct-meta-prompt",
                    "content": "Prompt body",
                    "metadata": { "description": "Direct prompt description" }
                },
                {
                    "kind": "theme",
                    "name": "direct-meta-theme",
                    "metadata": { "description": "Direct theme", "accent": "teal" }
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resources-skill-only" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "skill",
                    "name": "gated-skill",
                    "description": "Gated skill",
                    "content": "Body"
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resources-prompt-only" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "prompt",
                    "name": "gated-prompt",
                    "description": "Gated prompt",
                    "content": "Body"
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resources-theme-only" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "theme",
                    "name": "gated-theme",
                    "metadata": { "accent": "green" }
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resources-empty-name" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "skill",
                    "name": "   ",
                    "description": "Unnamed",
                    "content": "Body"
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resources-oversized-entries" => {
            let mut virtual_resources = Map::new();
            for index in 0..65 {
                virtual_resources.insert(
                    format!("references/doc-{index:02}.md"),
                    Value::String("ok".to_string()),
                );
            }
            Some(json!({
                "tools": [],
                "commands": [],
                "resources": [
                    {
                        "kind": "skill",
                        "name": "too-many-virtual",
                        "description": "Exceeds 64 virtual resource entries",
                        "content": "Body",
                        "virtual_resources": virtual_resources
                    }
                ],
                "protocol_version": 1,
                "api_version": 1
            }))
        }
        "resources-oversized-bytes" => {
            let big = "a".repeat(64 * 1024);
            Some(json!({
                "tools": [],
                "commands": [],
                "resources": [
                    {
                        "kind": "skill",
                        "name": "too-large-virtual",
                        "description": "Exceeds 64 KiB virtual resources",
                        "content": "Body",
                        "virtual_resources": {
                            "references/big.md": big
                        }
                    }
                ],
                "protocol_version": 1,
                "api_version": 1
            }))
        }
        "resources-bad-virtual-key" => Some(json!({
            "tools": [],
            "commands": [],
            "resources": [
                {
                    "kind": "skill",
                    "name": "bad-virtual-key",
                    "description": "Invalid traversal key",
                    "content": "Body",
                    "virtual_resources": {
                        "../escape.md": "nope"
                    }
                }
            ],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resource-discovery" => Some(json!({
            "tools": [],
            "commands": [
                { "name": "cancels", "description": "Return received cancellation call ids" },
                { "name": "last_hook", "description": "Return last received hook params" }
            ],
            "hooks": ["resource_discovery"],
            "protocol_version": 1,
            "api_version": 1
        })),
        "resource-discovery-and-core-hook" => Some(json!({
            "tools": [],
            "commands": [],
            "hooks": ["before_tool_call", "resource_discovery"],
            "protocol_version": 1,
            "api_version": 1
        })),
        _ => None,
    }
}

pub(super) fn handle_resource_discovery_hook(
    shared: &Arc<V2Shared>,
    id: Value,
    params: Value,
) -> bool {
    let hook = params.get("hook").and_then(Value::as_str).unwrap_or("");
    if hook != "resource_discovery" {
        return false;
    }
    *shared.last_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(params.clone());
    let payload = params.get("payload").cloned().unwrap_or(Value::Null);
    let call_id = params
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if let Some(sleep_ms) = payload.get("sleep_ms").and_then(Value::as_u64) {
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
            let deadline = Instant::now() + Duration::from_millis(sleep_ms);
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
                shared.respond_result(&id, json!({ "skills": [], "prompts": [], "themes": [] }));
            }
            shared
                .cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&call_id);
        });
        return true;
    }

    if payload.get("return_null").and_then(Value::as_bool) == Some(true) {
        shared.respond_result(&id, Value::Null);
        return true;
    }

    if payload.get("return_invalid").and_then(Value::as_bool) == Some(true) {
        shared.respond_result(&id, json!(["not-an-object"]));
        return true;
    }

    if let Some(delay_ms) = payload.get("delay_ms").and_then(Value::as_u64) {
        let shared = Arc::clone(shared);
        let scope_session_id = params
            .get("scope")
            .and_then(|s| s.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let workspace = payload
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let saw_lease = params.get("call_lease").is_some();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(delay_ms));
            shared.respond_result(
                &id,
                json!({
                    "skills": [
                        {
                            "name": "discovered-rpc-skill",
                            "description": format!("Discovered for {workspace} in {scope_session_id}"),
                            "body": "# Discovered Skill\nRun checks."
                        }
                    ],
                    "themes": [
                        {
                            "name": "discovered-theme",
                            "data": {
                                "call_id": call_id,
                                "session_id": scope_session_id,
                                "saw_lease": saw_lease
                            }
                        }
                    ]
                }),
            );
        });
        return true;
    }

    let workspace = payload
        .get("workspace")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let session_id = params
        .get("scope")
        .and_then(|s| s.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let saw_lease = params.get("call_lease").is_some();

    shared.respond_result(
        &id,
        json!({
            "skills": [
                {
                    "name": "discovered-rpc-skill",
                    "description": format!("Discovered for {workspace} in {session_id}"),
                    "body": "# Discovered Skill\nRun checks.",
                    "license": "MIT",
                    "virtual_resources": {
                        "references/info.md": "info"
                    }
                }
            ],
            "templates": [
                {
                    "name": "discovered-template",
                    "description": "Template from hook",
                    "body": "Hello {{name}}"
                }
            ],
            "prompts": [
                {
                    "name": "discovered-prompt",
                    "description": "Prompt from hook",
                    "body": "Prompt body"
                }
            ],
            "themes": [
                {
                    "name": "discovered-theme",
                    "description": "Theme from hook",
                    "data": { "accent": "amber", "saw_lease": saw_lease, "call_id": call_id }
                }
            ]
        }),
    );
    true
}
