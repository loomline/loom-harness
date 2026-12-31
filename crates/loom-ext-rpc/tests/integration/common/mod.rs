#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::{CancellationToken, Tool, ToolContext, ToolResult, ToolUpdateSender};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, COMMAND_REGISTER,
    CONTEXT_READ, CommandContext, EVENT_SUBSCRIBE, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HostServiceRouter, MIDDLEWARE_REGISTER, MODEL_REQUEST, RuntimeAdapter,
    ServiceCall, ServiceError, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};

pub const STANDARD_CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    EVENT_SUBSCRIBE,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    CONTEXT_READ,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
    "custom:echo",
];

pub fn caps(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|s| (*s).to_string()).collect()
}

pub fn v2_spec(id: &str, requires: &[&str], extra_args: &[&str]) -> ExtensionLoadSpec {
    v2_spec_with_limits(id, requires, extra_args, default_limits_json())
}

pub fn default_limits_json() -> Value {
    json!({
        "max_message_bytes": 1024 * 1024,
        "request_timeout_ms": 5000,
        "startup_timeout_ms": 5000,
        "shutdown_grace_ms": 300,
        "max_stderr_line_bytes": 4096
    })
}

pub fn v2_spec_with_limits(
    id: &str,
    requires: &[&str],
    extra_args: &[&str],
    limits: Value,
) -> ExtensionLoadSpec {
    let mut args = vec!["--v2"];
    args.extend_from_slice(extra_args);
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": args,
                "limits": limits
            }),
            entry: None,
            description: Some("V2 bidirectional RPC fixture".to_string()),
            requires: requires.iter().map(|s| (*s).to_string()).collect(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    }
}

pub struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: call.service,
        })
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

pub async fn load(
    id: &str,
    extra_args: &[&str],
) -> (RpcRuntimeAdapter, Box<dyn AdapterGeneration>) {
    let adapter = RpcRuntimeAdapter::new().with_default_scope(AbiExecutionScope::root("test-sess"));
    let router = Arc::new(NoopRouter);
    let spec = v2_spec(id, STANDARD_CAPS, extra_args);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(STANDARD_CAPS),
            router,
        ))
        .await
        .expect("load_generation should succeed");
    assert!(
        generation.load_errors().is_empty(),
        "unexpected load errors: {:?}",
        generation.load_errors()
    );
    (adapter, generation)
}

pub fn find_tool(generation: &dyn AdapterGeneration, name: &str) -> Arc<dyn Tool> {
    generation
        .contributions()
        .tools()
        .find(|t| t.tool.name() == name)
        .unwrap_or_else(|| panic!("tool `{name}` is not registered"))
        .tool
        .clone()
}

pub fn tool_context(call_id: &str) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: String::new(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

pub fn tool_context_with_updates(call_id: &str, sender: ToolUpdateSender) -> ToolContext {
    ToolContext {
        updates: Some(sender),
        ..tool_context(call_id)
    }
}

pub async fn run_command(generation: &dyn AdapterGeneration, name: &str, args: &str) -> String {
    let command = generation
        .contributions()
        .commands()
        .find(|c| c.spec().name == name)
        .unwrap_or_else(|| panic!("command `{name}` is not registered"))
        .clone();
    command
        .execute(
            args,
            CommandContext {
                scope: AbiExecutionScope::root("test-sess"),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect("command should not fail")
        .output
        .unwrap_or_default()
}

pub fn text_content(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub async fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        // Yield to the tokio runtime so single-threaded tests do not starve
        // background supervisor tasks that reap exited child processes.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn read_pid(path: &Path) -> Option<u32> {
    wait_until(Duration::from_secs(2), || path.exists()).await;
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub fn process_alive(_pid: u32) -> bool {
    false
}
