use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_ext::abi::{
    COMMAND_REGISTER, EVENT_SUBSCRIBE, HOOK_REGISTER, HostServiceRouter, MIDDLEWARE_REGISTER,
    PROVIDER_REGISTER, RuntimeAdapter, SESSION_WRITE, SKILL_REGISTER, SUBAGENT_REGISTER,
    ServiceCall, ServiceError, TEMPLATE_REGISTER, TOOL_REGISTER,
};
use loom_layout::WorkspaceLayout;
use loom_script::{EXTENSION_API_VERSION, LuaRuntimeAdapter, discover_lua_specs};
use serde_json::{Value, json};

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

fn ext_dir(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("extensions")
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_loose(workspace: &Path, name: &str, source: &str) {
    write_file(&ext_dir(workspace).join(name), source);
}

fn write_package(workspace: &Path, dir: &str, manifest: &str, source: &str) {
    let root = ext_dir(workspace).join(dir);
    write_file(&root.join("manifest.toml"), manifest);
    write_file(&root.join("main.lua"), source);
}

fn manifest(name: &str, version: &str, extra: &str) -> String {
    format!("name = \"{name}\"\nversion = \"{version}\"\n{extra}")
}

fn tool_source(name: &str, output: &str) -> String {
    format!(
        "loom.register_tool{{\n  name = \"{name}\",\n  execute = function() return \"{output}\" end,\n}}\n"
    )
}

fn standard_caps() -> BTreeSet<String> {
    [
        TOOL_REGISTER,
        COMMAND_REGISTER,
        PROVIDER_REGISTER,
        HOOK_REGISTER,
        EVENT_SUBSCRIBE,
        MIDDLEWARE_REGISTER,
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        SUBAGENT_REGISTER,
        SESSION_WRITE,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[test]
fn extension_api_version_matches_documented_value() {
    assert_eq!(EXTENSION_API_VERSION, 1);
}

#[tokio::test]
async fn capabilities_and_discovery_cover_loose_packages_and_failures() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    write_loose(workspace, "loose.lua", &tool_source("loose_tool", "loose"));
    let source_pkg = tool_source("pkg_tool", "pkg");
    write_package(
        workspace,
        "pkg",
        &manifest(
            "pkg",
            "1.2.3",
            "api_version = \"1\"\nrequires = [\"tool:register\"]\nentry = \"main.lua\"\n",
        ),
        &source_pkg,
    );
    let source_future = tool_source("future_tool", "future");
    write_package(
        workspace,
        "future",
        &manifest(
            "future",
            "0.1.0",
            "api_version = \">=2\"\nrequires = [\"tool:register\"]\nentry = \"main.lua\"\n",
        ),
        &source_future,
    );
    let source_gated = tool_source("gated_tool", "gated");
    write_package(
        workspace,
        "gated",
        &manifest(
            "gated",
            "0.1.0",
            "requires = [\"feature:nope\"]\nentry = \"main.lua\"\n",
        ),
        &source_gated,
    );
    let source_bad = tool_source("bad_tool", "bad");
    write_package(
        workspace,
        "bad",
        &manifest("bad", "0.1.0", "requires = [\n"),
        &source_bad,
    );

    let caps = standard_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(workspace, ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert_eq!(
        discovered.load_errors.len(),
        1,
        "{:?}",
        discovered.load_errors
    );
    assert!(
        discovered
            .load_errors
            .iter()
            .any(|e| e.extension_id == "bad"),
        "{:?}",
        discovered.load_errors
    );

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    let names: Vec<String> = generation
        .contributions()
        .tools()
        .map(|t| t.tool.name().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["loose_tool".to_string(), "pkg_tool".to_string()]
    );
    assert_eq!(
        generation.load_errors().len(),
        2,
        "{:?}",
        generation.load_errors()
    );
    assert!(
        generation.load_errors().iter().any(|e| {
            e.extension_id == "future" && e.message.contains("requires extension API >=2")
        }),
        "{:?}",
        generation.load_errors()
    );
    assert!(
        generation.load_errors().iter().any(|e| {
            e.extension_id == "gated" && e.message.contains("missing requirement: feature:nope")
        }),
        "{:?}",
        generation.load_errors()
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn runtime_registrations_require_operation_capability_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let ops = [
        (
            "no_tool",
            "tool:register",
            "loom.register_tool{ name = \"t\", execute = function() return \"x\" end }\n",
        ),
        (
            "no_command",
            "command:register",
            "loom.register_command{ name = \"c\", execute = function() return \"x\" end }\n",
        ),
        (
            "no_provider",
            "provider:register",
            "loom.register_provider{ name = \"p\", stream = function() return {} end }\n",
        ),
        (
            "no_hook",
            "hook:register",
            "loom.on(\"before_tool_call\", function() end)\n",
        ),
        (
            "no_event",
            "event:subscribe",
            "loom.on(\"agent_start\", function() end)\n",
        ),
        (
            "no_middleware",
            "middleware:register",
            "loom.register_middleware{ model_call = function() end }\n",
        ),
        (
            "no_skill",
            "skill:register",
            "loom.register_skill{ name = \"s\", instructions = \"i\" }\n",
        ),
        (
            "no_template",
            "template:register",
            "loom.register_template{ name = \"t\", template = \"x\" }\n",
        ),
        (
            "no_subagent",
            "subagent:register",
            "loom.register_subagent{ name = \"s\" }\n",
        ),
        (
            "no_mcp_server",
            "mcp:register",
            "loom.register_mcp_server(\"srv\", { command = \"echo\" })\n",
        ),
    ];
    for (dir_name, _, source) in ops {
        write_package(
            workspace,
            dir_name,
            &manifest(dir_name, "0.1.0", "requires = []\nentry = \"main.lua\"\n"),
            source,
        );
    }

    let caps = standard_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(workspace, ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    let contrib = generation.contributions();
    assert_eq!(contrib.tools().count(), 0);
    assert_eq!(contrib.commands().count(), 0);
    assert_eq!(contrib.providers().count(), 0);
    assert_eq!(contrib.hooks().count(), 0);
    assert_eq!(contrib.middlewares().count(), 0);
    assert_eq!(contrib.resources().count(), 0);
    assert_eq!(contrib.subagents().count(), 0);
    assert_eq!(contrib.mcp_servers().count(), 0);

    let errors = generation.load_errors();
    for (dir_name, token, _) in ops {
        let expected = format!("missing capability: {token}");
        assert!(
            errors
                .iter()
                .any(|error| error.extension_id == dir_name && error.message.contains(&expected)),
            "missing `{expected}` for {dir_name} in {errors:?}"
        );
    }
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn register_mcp_server_succeeds_with_explicit_grant_and_rejects_bad_config() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    write_package(
        workspace,
        "mcp_ok",
        &manifest(
            "mcp_ok",
            "0.1.0",
            "requires = [\"mcp:register\"]\nentry = \"main.lua\"\n",
        ),
        "loom.register_mcp_server(\"alpha\", { command = \"echo\", args = { \"hi\" } })\n",
    );
    write_package(
        workspace,
        "mcp_bad_cfg",
        &manifest(
            "mcp_bad_cfg",
            "0.1.0",
            "requires = [\"mcp:register\"]\nentry = \"main.lua\"\n",
        ),
        "loom.register_mcp_server(\"beta\", { \"not\", \"an\", \"object\" })\n",
    );

    let mut caps = standard_caps();
    caps.insert(loom_ext::abi::MCP_REGISTER.to_string());
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(workspace, ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(discovered.load_errors.is_empty());

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    let entries: Vec<_> = generation.contributions().mcp_servers().collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "mcp_ok");
    assert_eq!(entries[0].2.name, "alpha");
    assert_eq!(
        entries[0].2.config,
        serde_json::json!({ "command": "echo", "args": ["hi"] })
    );
    assert!(
        generation
            .load_errors()
            .iter()
            .any(|e| e.extension_id == "mcp_bad_cfg" && e.message.contains("JSON object")),
        "{:?}",
        generation.load_errors()
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn middleware_points_enforce_data_plane_capabilities_in_lua() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();

    let cases = [
        (
            "mw_no_model_req",
            "middleware:register",
            "loom.register_middleware{ model_call = function(req, next) return next(req) end }\n",
            "model:request",
        ),
        (
            "mw_no_tool_intercept",
            "middleware:register",
            "loom.register_middleware{ tool_call = function(call, next) return next(call) end }\n",
            "tool:intercept",
        ),
        (
            "mw_no_context_compaction",
            "middleware:register",
            "loom.register_middleware{ compaction = function(msgs, next) return next(msgs) end }\n",
            "host-only",
        ),
        (
            "mw_no_context_prompt",
            "middleware:register",
            "loom.register_middleware{ system_prompt = function(p, next) return next(p) end }\n",
            "host-only",
        ),
    ];
    for (dir_name, cap, source, _) in cases {
        write_package(
            workspace,
            dir_name,
            &manifest(
                dir_name,
                "0.1.0",
                &format!("requires = [\"{cap}\"]\nentry = \"main.lua\"\n"),
            ),
            source,
        );
    }

    let mut caps = standard_caps();
    caps.insert(loom_ext::abi::MODEL_REQUEST.to_string());
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(workspace, ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(discovered.load_errors.is_empty());

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    for (dir_name, _, _, expected_cap) in cases {
        assert!(
            generation
                .load_errors()
                .iter()
                .any(|e| e.extension_id == dir_name && e.message.contains(expected_cap)),
            "expected {dir_name} to fail with `{expected_cap}`, got {:?}",
            generation.load_errors()
        );
    }
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
