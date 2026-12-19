#![allow(dead_code)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, Tool, ToolContext, ToolResult, ToolUpdateSender};
use loom_ext::{
    COMMAND_REGISTER, EVENT_SUBSCRIBE, ExtensionHost, ExtensionManifest, ExtensionSnapshot,
    TOOL_REGISTER,
};
use loom_ext_rpc::{RpcExtension, RpcExtensionOptions, RpcProcessConfig, load_rpc_generation};
use serde_json::Value;

pub const REQUIRES: [&str; 3] = [TOOL_REGISTER, COMMAND_REGISTER, EVENT_SUBSCRIBE];

pub fn manifest_with_requires(name: &str, requires: &[&str]) -> ExtensionManifest {
    ExtensionManifest {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        api_version: None,
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: requires.iter().map(|token| token.to_string()).collect(),
        sha256: None,
        description: Some("RPC fixture extension".to_string()),
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

pub fn fixture_config(args: &[&str]) -> RpcProcessConfig {
    RpcProcessConfig::new(env!("CARGO_BIN_EXE_loom-rpc-fixture")).args(args.iter().copied())
}

pub fn options_with_requires(name: &str, requires: &[&str], args: &[&str]) -> RpcExtensionOptions {
    RpcExtensionOptions::new(manifest_with_requires(name, requires), fixture_config(args))
}

pub fn standard_options(name: &str, args: &[&str]) -> RpcExtensionOptions {
    options_with_requires(name, &REQUIRES, args)
}

pub fn load(name: &str, args: &[&str]) -> (ExtensionHost, Arc<ExtensionSnapshot>, RpcExtension) {
    let host = ExtensionHost::default();
    let extension =
        futures::executor::block_on(load_rpc_generation(&host, standard_options(name, args)))
            .expect("fixture extension should load");
    let snapshot = host.current();
    (host, snapshot, extension)
}

pub fn tool_context(call_id: &str) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: String::new(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

pub fn tool_context_with_updates(call_id: &str, sender: ToolUpdateSender) -> ToolContext {
    ToolContext {
        updates: Some(sender),
        ..tool_context(call_id)
    }
}

pub fn find_tool(snapshot: &ExtensionSnapshot, name: &str) -> Arc<dyn Tool> {
    snapshot
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("tool `{name}` is not registered"))
}

pub fn execute_tool(tool: &Arc<dyn Tool>, args: Value, call_id: &str) -> ToolResult {
    futures::executor::block_on(tool.execute(args, tool_context(call_id)))
}

pub fn run_command(snapshot: &ExtensionSnapshot, name: &str, args: &str) -> String {
    futures::executor::block_on(snapshot.run_command(name, args))
        .expect("command should not fail")
        .unwrap_or_else(|| panic!("command `{name}` is not registered"))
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

pub fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn read_pid(path: &Path) -> Option<u32> {
    wait_until(Duration::from_secs(2), || path.exists());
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
pub fn process_alive(pid: u32) -> bool {
    let _ = pid;
    false
}
