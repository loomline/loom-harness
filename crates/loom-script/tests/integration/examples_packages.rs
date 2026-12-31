use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ContentBlock, ExecutionMode, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use loom_ext::abi::{
    AbiExecutionScope, BusEnvelope, COMMAND_REGISTER, CommandContext, EVENT_PUBLISH,
    EVENT_SUBSCRIBE, HostServiceRouter, RuntimeAdapter, STATE_WRITE, ServiceCall, ServiceError,
    TOOL_EXECUTE, TOOL_REGISTER, UI_REQUEST, parse_abi_manifest_toml,
};
use loom_script::{LuaRuntimeAdapter, discover_lua_specs_in_dirs, validate_lua_file};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn example_dir(name: &str) -> PathBuf {
    repo_root().join("extensions/examples").join(name)
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RecordedCall {
    extension_id: String,
    generation: u64,
    service: String,
    method: String,
    params: Value,
}

#[derive(Default)]
struct ExampleRouter {
    calls: Mutex<Vec<RecordedCall>>,
    next_entry: AtomicUsize,
}

impl ExampleRouter {
    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl HostServiceRouter for ExampleRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push(RecordedCall {
            extension_id: call.extension_id.clone(),
            generation: call.generation,
            service: call.service.clone(),
            method: call.method.clone(),
            params: call.params.clone(),
        });
        match (call.service.as_str(), call.method.as_str()) {
            ("session_log", "set_state") | ("session_log", "append_entry") => {
                let id = self.next_entry.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!(format!("entry-{id}")))
            }
            ("nested_tool", "execute") => {
                let tool_name = call
                    .params
                    .get("name")
                    .or_else(|| call.params.get("tool_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if tool_name == "missing" {
                    return Ok(json!({
                        "content": [{ "type": "text", "text": "missing body" }],
                        "is_error": true,
                        "error": "missing host tool",
                    }));
                }
                let path = call
                    .params
                    .get("arguments")
                    .and_then(|v| v.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or("none");
                Ok(json!({
                    "content": [{ "type": "text", "text": format!("nested:{tool_name}:{path}") }],
                    "is_error": false,
                }))
            }
            _ => Ok(json!({ "ok": true })),
        }
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec![
            "session_log".to_string(),
            "ui".to_string(),
            "bus".to_string(),
            "nested_tool".to_string(),
        ]
    }
}

fn example_caps() -> BTreeSet<String> {
    [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        STATE_WRITE,
        EVENT_SUBSCRIBE,
        EVENT_PUBLISH,
        UI_REQUEST,
        TOOL_EXECUTE,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[test]
fn example_package_manifests_parse_and_scripts_compile() {
    let hello = example_dir("loom-hello");
    let hello_manifest =
        parse_abi_manifest_toml(&std::fs::read_to_string(hello.join("manifest.toml")).unwrap())
            .unwrap();
    assert_eq!(hello_manifest.name, "loom-hello");
    assert_eq!(hello_manifest.version, "0.1.0");
    assert_eq!(hello_manifest.api_version, 1);
    assert_eq!(hello_manifest.entry.as_deref(), Some("main.lua"));
    assert!(hello_manifest.description.is_some());
    for required in [
        "tool:register",
        "command:register",
        "state:write",
        "event:subscribe",
        "event:publish",
        "ui:request",
    ] {
        assert!(
            hello_manifest
                .requires
                .iter()
                .any(|token| token == required),
            "missing requirement {required}"
        );
    }

    let codemode = example_dir("loom-codemode");
    let codemode_manifest =
        parse_abi_manifest_toml(&std::fs::read_to_string(codemode.join("manifest.toml")).unwrap())
            .unwrap();
    assert_eq!(codemode_manifest.name, "loom-codemode");
    assert_eq!(codemode_manifest.version, "0.1.0");
    assert_eq!(codemode_manifest.api_version, 1);
    assert_eq!(codemode_manifest.entry.as_deref(), Some("main.lua"));
    assert_eq!(
        codemode_manifest.requires,
        vec![
            "tool:register".to_string(),
            "command:register".to_string(),
            "tool:execute".to_string(),
        ]
    );

    for dir in [&hello, &codemode] {
        assert!(!dir.join("Cargo.toml").exists());
        validate_lua_file(&dir.join("main.lua")).unwrap();
    }
}

#[tokio::test]
async fn hello_example_exposes_command_tool_metadata_state_ui_and_bus() {
    let caps = example_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs_in_dirs(
        &[],
        &[example_dir("loom-hello")],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
    let router = Arc::new(ExampleRouter::default());
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    assert_eq!(generation.generation(), 1);
    let contrib = generation.contributions();

    let tool: Arc<dyn Tool> = contrib
        .tools()
        .find(|t| t.tool.name() == "hello_echo")
        .expect("missing hello_echo")
        .tool
        .clone();
    assert!(tool.description().contains("loom-hello"));
    assert_eq!(tool.parameters()["properties"]["name"]["type"], "string");
    assert_eq!(tool.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(tool.scope(), ToolScope::All);
    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert_eq!(tool.namespace(), Some("hello"));
    assert!(tool.default_active());
    assert!(tool.is_read_only());
    assert_eq!(
        tool.annotations(),
        ToolAnnotations {
            read_only_hint: true,
            idempotent_hint: true,
            ..ToolAnnotations::default()
        }
    );

    let result = tool
        .execute(json!({ "name": "Ada" }), tool_ctx("hello_echo"))
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(text_of(&result), "hello, Ada");
    let result = tool.execute(json!({}), tool_ctx("hello_echo")).await;
    assert_eq!(text_of(&result), "hello, world");

    let hello_cmd = contrib
        .commands()
        .find(|c| c.spec().name == "hello")
        .unwrap()
        .clone();
    let output = hello_cmd
        .execute(
            " Ada ",
            CommandContext {
                scope: AbiExecutionScope::root("sess-1"),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(output.output.as_deref(), Some("hello, Ada"));

    let calls = router.calls();
    assert!(calls.iter().any(|c| {
        c.extension_id == "loom-hello"
            && c.generation == 1
            && c.service == "session_log"
            && c.method == "set_state"
            && c.params["key"] == "hello.greeting"
            && c.params["value"] == json!({ "name": "Ada", "greeting": "hello, Ada" })
    }));
    assert!(calls.iter().any(|c| {
        c.extension_id == "loom-hello"
            && c.service == "ui"
            && c.method == "set_descriptor"
            && c.params["id"] == "hello-status"
            && c.params["slot"] == "status"
            && c.params["text"] == "hello, Ada"
    }));
    assert!(calls.iter().any(|c| {
        c.extension_id == "loom-hello"
            && c.service == "bus"
            && c.method == "publish"
            && c.params["topic"] == "hello/announce"
            && c.params["payload"] == json!({ "name": "Ada", "entry_id": "entry-1" })
    }));

    let hello_bus_cmd = contrib
        .commands()
        .find(|c| c.spec().name == "hello-bus")
        .unwrap()
        .clone();
    let before = hello_bus_cmd
        .execute(
            "",
            CommandContext {
                scope: AbiExecutionScope::root("sess-1"),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(before.output.as_deref(), Some("no hello/echo messages"));

    generation
        .dispatch_bus(loom_ext::abi::BusDispatchRequest::new(BusEnvelope {
            topic: "hello/echo".to_string(),
            payload: json!({ "name": "Grace" }),
            sender: "test".to_string(),
            generation: 1,
            scope: AbiExecutionScope::root("sess-1"),
        }))
        .await
        .unwrap();
    let after = hello_bus_cmd
        .execute(
            "",
            CommandContext {
                scope: AbiExecutionScope::root("sess-1"),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(after.output.as_deref(), Some("last echo: Grace"));
    assert!(generation.take_runtime_errors().is_empty());
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn codemode_example_runs_composite_host_tool_steps() {
    let caps = example_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs_in_dirs(
        &[],
        &[example_dir("loom-codemode")],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
    let router = Arc::new(ExampleRouter::default());
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let contrib = generation.contributions();

    let tool: Arc<dyn Tool> = contrib
        .tools()
        .find(|t| t.tool.name() == "codemode_run")
        .expect("missing codemode_run")
        .tool
        .clone();
    assert!(tool.description().contains("ctx.execute_tool"));
    assert_eq!(tool.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert_eq!(tool.namespace(), Some("codemode"));
    assert!(tool.default_active());

    let result = tool
        .execute(
            json!({
                "steps": [
                    { "tool": "read", "arguments": { "path": "src/main.rs" } },
                    { "tool": "glob", "arguments": { "path": "docs" } },
                ],
            }),
            tool_ctx("codemode_run"),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(
        output,
        json!({
            "completed": 2,
            "requested": 2,
            "stopped_early": false,
            "results": [
                { "tool": "read", "is_error": false, "text": "nested:read:src/main.rs" },
                { "tool": "glob", "is_error": false, "text": "nested:glob:docs" },
            ],
        })
    );
    let nested_calls: Vec<_> = router
        .calls()
        .into_iter()
        .filter(|c| c.service == "nested_tool" && c.method == "execute")
        .collect();
    assert_eq!(nested_calls.len(), 2);
    assert_eq!(nested_calls[0].extension_id, "loom-codemode");
    assert_eq!(nested_calls[0].generation, 1);
    assert_eq!(
        nested_calls[0].params["options"]["parent_call_id"],
        "call-1"
    );
    assert!(
        nested_calls[0].params["options"].get("depth").is_none(),
        "adapter must not pass spoofable depth in JSON"
    );

    let result = tool
        .execute(
            json!({
                "steps": [
                    { "tool": "missing", "arguments": { "path": "x" } },
                    { "tool": "read", "arguments": { "path": "never" } },
                ],
                "stop_on_error": true,
            }),
            tool_ctx("codemode_run"),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(output["completed"], json!(1));
    assert_eq!(output["requested"], json!(2));
    assert_eq!(output["stopped_early"], json!(true));
    assert_eq!(output["results"][0]["tool"], json!("missing"));
    assert_eq!(output["results"][0]["is_error"], json!(true));
    assert_eq!(output["results"][0]["error"], json!("missing host tool"));

    let cmd = contrib
        .commands()
        .find(|c| c.spec().name == "codemode")
        .unwrap()
        .clone();
    let output = cmd
        .execute(
            " read ",
            CommandContext {
                scope: AbiExecutionScope::root("sess-1"),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(output.output.as_deref(), Some("nested:read:none"));
    let usage = cmd
        .execute(
            "",
            CommandContext {
                scope: AbiExecutionScope::root("sess-1"),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        usage.output.as_deref(),
        Some("usage: /codemode <host-tool-name>")
    );
    assert!(generation.take_runtime_errors().is_empty());
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
