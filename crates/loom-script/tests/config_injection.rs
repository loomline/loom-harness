use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, AgentKind, BackgroundWorkSummary, EVENT_SUBSCRIBE,
    HostServiceRouter, LifecycleEvent, RuntimeAdapter, SESSION_WRITE, ServiceCall, ServiceError,
    SessionStartReason, TOOL_REGISTER,
};
use loom_layout::WorkspaceLayout;
use loom_script::{LuaRuntimeAdapter, discover_lua_specs};
use serde_json::{Value, json};

fn ext_dir(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("extensions")
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    write_file(&ext_dir(workspace).join(name), source);
}

fn write_package(workspace: &Path, name: &str, manifest: &str, entry: &str, source: &str) {
    let dir = ext_dir(workspace).join(name);
    write_file(&dir.join("manifest.toml"), manifest);
    write_file(&dir.join(entry), source);
}

fn configs(entries: &[(&str, Value)]) -> BTreeMap<String, Value> {
    entries
        .iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect()
}

fn caps() -> BTreeSet<String> {
    [TOOL_REGISTER, EVENT_SUBSCRIBE, SESSION_WRITE]
        .into_iter()
        .map(str::to_string)
        .collect()
}

#[derive(Default)]
struct RecordingRouter {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingRouter {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

#[async_trait]
impl HostServiceRouter for RecordingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == "session_log" && call.method == "append_entry" {
            let mut entries = self.entries.lock().unwrap();
            let ns = call
                .params
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("extension")
                .to_string();
            let data = call.params.get("data").cloned().unwrap_or(Value::Null);
            entries.push((ns, data));
            return Ok(json!(format!("entry-{}", entries.len())));
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["session_log".to_string()]
    }
}

fn text_result(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

async fn load_with_configs(
    dir: &Path,
    extension_configs: BTreeMap<String, Value>,
    router: Arc<dyn HostServiceRouter>,
) -> (loom_script::LuaDiscoveryResult, Box<dyn AdapterGeneration>) {
    let cap_set = caps();
    let cap_list: Vec<String> = cap_set.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir, ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &extension_configs,
    );
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            cap_set.clone(),
            router,
        ))
        .await
        .unwrap();
    (discovered, generation)
}

async fn call_tool(generation: &dyn AdapterGeneration, name: &str) -> loom_core::ToolResult {
    call_tool_in_set(generation.contributions(), name).await
}

async fn call_tool_in_set(
    contributions: &loom_ext::abi::ExtensionContributionSet,
    name: &str,
) -> loom_core::ToolResult {
    let tool = contributions
        .tools()
        .find(|contrib| contrib.tool.name() == name)
        .unwrap_or_else(|| panic!("tool `{name}` not registered"))
        .tool
        .clone();
    tool.execute(
        json!({}),
        loom_core::ToolContext {
            call_id: "call-1".to_string(),
            tool_name: name.to_string(),
            cancel: loom_core::CancellationToken::new(),
            updates: None,
            nested_depth: 0,
            ..Default::default()
        },
    )
    .await
}

const CONFIG_TOOL: &str = r#"
loom.register_tool{
  name = "get_config",
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.config.greeting),
      tostring(ctx.config.count),
      tostring(ctx.config.enabled),
      tostring(ctx.config.unknown),
      type(ctx.config),
    }, ":")
  end,
}
"#;

#[tokio::test]
async fn schema_config_is_validated_injected_and_enabled_is_stripped() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "configured",
        "name = \"configured\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nconfig_schema = \"config.schema.json\"\n",
        "main.lua",
        CONFIG_TOOL,
    );
    write_file(
        &ext_dir(dir.path())
            .join("configured")
            .join("config.schema.json"),
        r#"{
          "type": "object",
          "properties": {
            "greeting": {"type": "string"},
            "count": {"type": "integer"}
          },
          "required": ["greeting"]
        }"#,
    );
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(
        dir.path(),
        configs(&[(
            "configured",
            json!({ "greeting": "hi", "count": 2, "enabled": true }),
        )]),
        router,
    )
    .await;
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let result = call_tool(generation.as_ref(), "get_config").await;
    assert!(!result.is_error, "{}", text_result(&result));
    assert_eq!(text_result(&result), "hi:2:nil:nil:table");
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn missing_config_provides_empty_table() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"get_config\", execute = function(args, ctx) return type(ctx.config) .. \":\" .. tostring(next(ctx.config)) end }\n",
    );
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(dir.path(), BTreeMap::new(), router).await;
    assert!(discovered.load_errors.is_empty());
    assert!(generation.load_errors().is_empty());
    let result = call_tool(generation.as_ref(), "get_config").await;
    assert_eq!(text_result(&result), "table:nil");
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn loose_script_config_without_schema_strips_only_enabled_flag() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", CONFIG_TOOL);
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(
        dir.path(),
        configs(&[("ext", json!({ "enabled": true }))]),
        router,
    )
    .await;
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
    assert!(generation.load_errors().is_empty());
    let result = call_tool(generation.as_ref(), "get_config").await;
    assert_eq!(text_result(&result), "nil:nil:nil:nil:table");
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn disabled_extension_is_skipped_without_errors() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "disabled.lua",
        "loom.register_tool{ name = \"disabled_tool\", execute = function() return \"x\" end }\n",
    );
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(
        dir.path(),
        configs(&[("disabled", json!({ "enabled": false }))]),
        router,
    )
    .await;
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
    assert!(discovered.specs.is_empty());
    assert_eq!(generation.contributions().tools().count(), 0);
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn invalid_schema_config_fails_discovery() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "configured",
        "name = \"configured\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nconfig_schema = \"config.schema.json\"\n",
        "main.lua",
        CONFIG_TOOL,
    );
    write_file(
        &ext_dir(dir.path())
            .join("configured")
            .join("config.schema.json"),
        r#"{"type":"object","properties":{"greeting":{"type":"string"}},"required":["greeting"]}"#,
    );
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(
        dir.path(),
        configs(&[("configured", json!({ "greeting": 5 }))]),
        router,
    )
    .await;
    assert_eq!(generation.contributions().tools().count(), 0);
    assert_eq!(
        discovered.load_errors.len(),
        1,
        "{:?}",
        discovered.load_errors
    );
    assert_eq!(discovered.load_errors[0].extension_id, "configured");
    assert!(
        discovered.load_errors[0]
            .message
            .contains("invalid extension config"),
        "{}",
        discovered.load_errors[0].message
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn invalid_enabled_type_and_unknown_keys_fail_discovery() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "bad_enabled.lua",
        "loom.register_tool{ name = \"t1\", execute = function() return \"x\" end }\n",
    );
    write_script(
        dir.path(),
        "bad_unknown.lua",
        "loom.register_tool{ name = \"t2\", execute = function() return \"x\" end }\n",
    );
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(
        dir.path(),
        configs(&[
            ("bad_enabled", json!({ "enabled": "yes" })),
            ("bad_unknown", json!({ "unknown": true })),
        ]),
        router,
    )
    .await;
    assert_eq!(generation.contributions().tools().count(), 0);
    assert_eq!(
        discovered.load_errors.len(),
        2,
        "{:?}",
        discovered.load_errors
    );
    assert!(
        discovered
            .load_errors
            .iter()
            .any(|e| e.extension_id == "bad_enabled" && e.message.contains("enabled"))
    );
    assert!(
        discovered
            .load_errors
            .iter()
            .any(|e| e.extension_id == "bad_unknown" && e.message.contains("unknown config keys"))
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn missing_and_symlinked_schema_files_fail_discovery() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "missing",
        "name = \"missing\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nconfig_schema = \"absent.json\"\n",
        "main.lua",
        "loom.register_tool{ name = \"missing_tool\", execute = function() return \"x\" end }\n",
    );
    write_package(
        dir.path(),
        "linked",
        "name = \"linked\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nconfig_schema = \"link.json\"\n",
        "main.lua",
        "loom.register_tool{ name = \"linked_tool\", execute = function() return \"x\" end }\n",
    );
    let linked = ext_dir(dir.path()).join("linked");
    write_file(&linked.join("real.json"), r#"{"type":"object"}"#);
    #[cfg(unix)]
    std::os::unix::fs::symlink(linked.join("real.json"), linked.join("link.json")).unwrap();

    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) = load_with_configs(dir.path(), BTreeMap::new(), router).await;
    assert_eq!(generation.contributions().tools().count(), 0);
    let missing = discovered
        .load_errors
        .iter()
        .find(|error| error.extension_id == "missing")
        .unwrap_or_else(|| panic!("{:?}", discovered.load_errors));
    assert!(
        missing.message.contains("config schema") && missing.message.contains("absent.json"),
        "{}",
        missing.message
    );
    #[cfg(unix)]
    {
        let linked_error = discovered
            .load_errors
            .iter()
            .find(|error| error.extension_id == "linked")
            .unwrap_or_else(|| panic!("{:?}", discovered.load_errors));
        assert!(
            linked_error.message.contains("symbolic link"),
            "{}",
            linked_error.message
        );
    }
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

fn scope(session: &str, agent: &str) -> AbiExecutionScope {
    AbiExecutionScope {
        session_id: session.to_string(),
        agent_id: Some(agent.to_string()),
        parent_session_id: Some("parent-1".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("model-a".to_string()),
        trigger: Some("user".to_string()),
        workspace: None,
        background_work: BackgroundWorkSummary {
            active: 1,
            queued: 2,
        },
        host_metadata: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
    }
}

#[tokio::test]
async fn session_scope_flows_through_lifecycle_and_scoped_contributions() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "life.lua",
        r#"
loom.on("session_start", function(ev, ctx)
  loom.append_entry{ namespace = "life", data = {
    reason = ev.reason,
    session_id = ev.session_id,
    scope_session = ev.scope and ev.scope.session_id,
    agent_id = ev.agent_id,
    ctx_session = ctx.session_id,
    ctx_agent = ctx.agent_id,
    ctx_config = type(ctx.config),
  } }
end)
loom.register_tool{ name = "probe", execute = function(args, ctx)
  return tostring(ctx.session_id) .. ":" .. tostring(ctx.agent_id) .. ":" .. tostring(ctx.scope.session_id)
end }
"#,
    );
    let router = Arc::new(RecordingRouter::default());
    let (discovered, generation) =
        load_with_configs(dir.path(), BTreeMap::new(), router.clone()).await;
    assert!(discovered.load_errors.is_empty());
    assert!(generation.load_errors().is_empty());

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                session_id: Some("sess-event".to_string()),
            },
            scope("sess-scope", "agent-a"),
        ))
        .await
        .unwrap();
    let initial = router.entries();
    assert_eq!(initial.len(), 1, "{initial:?}");
    assert_eq!(
        initial[0].1,
        json!({
            "reason": "initial",
            "session_id": "sess-event",
            "scope_session": "sess-scope",
            "agent_id": "agent-a",
            "ctx_session": "sess-scope",
            "ctx_agent": "agent-a",
            "ctx_config": "table",
        })
    );

    let scoped = generation.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
        scope("sess-scope", "agent-a"),
    ));
    let result = call_tool_in_set(&scoped, "probe").await;
    assert_eq!(text_result(&result), "sess-scope:agent-a:sess-scope");

    generation
        .dispatch_lifecycle(loom_ext::abi::LifecycleDispatchRequest::new(
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Reload,
                session_id: Some("sess-2".to_string()),
            },
            scope("sess-b", "agent-b"),
        ))
        .await
        .unwrap();
    let entries = router.entries();
    let reload = entries.last().unwrap();
    assert_eq!(reload.1["reason"], "reload");
    assert_eq!(reload.1["session_id"], "sess-2");
    assert_eq!(reload.1["scope_session"], "sess-b");
    assert_eq!(reload.1["agent_id"], "agent-b");
    assert_eq!(reload.1["ctx_agent"], "agent-b");
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
