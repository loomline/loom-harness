use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_ext::{AgentKind, BackgroundWorkSummary, ExecutionScope};
use loom_script::{
    EntrySink, ExtensionHost, ExtensionOptions, SessionShutdownReason, SessionStartReason,
};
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

fn text_result(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

async fn call_tool(host: &ExtensionHost, name: &str) -> loom_core::ToolResult {
    let tool = host
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("tool `{name}` not registered"));
    tool.execute(
        json!({}),
        loom_core::ToolContext {
            call_id: "call-1".to_string(),
            tool_name: name.to_string(),
            cancel: loom_core::CancellationToken::new(),
            updates: None,
            nested_depth: 0,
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
    let options = ExtensionOptions::default()
        .with_workspace_trusted(true)
        .with_extension_configs(configs(&[(
            "configured",
            json!({"greeting": "hi", "count": 2, "enabled": true}),
        )]));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let result = call_tool(&host, "get_config").await;
    assert!(!result.is_error, "{}", text_result(&result));
    assert_eq!(text_result(&result), "hi:2:nil:nil:table");
}

#[tokio::test]
async fn missing_config_provides_empty_table() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"get_config\", execute = function(args, ctx) return type(ctx.config) .. \":\" .. tostring(next(ctx.config)) end }\n",
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    assert!(host.current().load_errors().is_empty());
    let result = call_tool(&host, "get_config").await;
    assert_eq!(text_result(&result), "table:nil");
}

#[tokio::test]
async fn loose_script_config_without_schema_strips_only_enabled_flag() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", CONFIG_TOOL);
    let options = ExtensionOptions::default()
        .with_workspace_trusted(true)
        .with_extension_configs(configs(&[("ext", json!({"enabled": true}))]));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let result = call_tool(&host, "get_config").await;
    assert_eq!(text_result(&result), "nil:nil:nil:nil:table");
}

#[tokio::test]
async fn disabled_extension_is_skipped_without_errors() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "disabled.lua",
        "loom.register_tool{ name = \"disabled_tool\", execute = function() return \"x\" end }\n",
    );
    let options = ExtensionOptions::default()
        .with_workspace_trusted(true)
        .with_extension_configs(configs(&[("disabled", json!({"enabled": false}))]));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert!(set.tools().is_empty());
    assert!(
        !set.extensions().iter().any(|info| info.name == "disabled"),
        "{:?}",
        set.extensions()
    );
}

#[tokio::test]
async fn invalid_schema_config_fails_load_and_skips_extension() {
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
    let options = ExtensionOptions::default()
        .with_workspace_trusted(true)
        .with_extension_configs(configs(&[("configured", json!({"greeting": 5}))]));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    let set = host.current();
    assert!(set.tools().is_empty());
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].source.ends_with("configured/manifest.toml"),
        "{}",
        errors[0].source
    );
    assert!(
        errors[0].message.contains("invalid extension config"),
        "{}",
        errors[0].message
    );
}

#[test]
fn invalid_enabled_type_fails_load() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"ext_tool\", execute = function() return \"x\" end }\n",
    );
    let options = ExtensionOptions::default()
        .with_workspace_trusted(true)
        .with_extension_configs(configs(&[("ext", json!({"enabled": "yes"}))]));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    let set = host.current();
    assert!(set.tools().is_empty());
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].message.contains("enabled"),
        "{}",
        errors[0].message
    );
}

#[test]
fn unknown_config_key_without_schema_fails_load() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
        "loom.register_tool{ name = \"ext_tool\", execute = function() return \"x\" end }\n",
    );
    let options = ExtensionOptions::default()
        .with_workspace_trusted(true)
        .with_extension_configs(configs(&[("ext", json!({"unknown": true}))]));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    let set = host.current();
    assert!(set.tools().is_empty());
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].message.contains("unknown config keys"),
        "{}",
        errors[0].message
    );
}

#[test]
fn missing_and_symlinked_schema_files_fail_load() {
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

    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.tools().is_empty());
    let errors = set.load_errors();
    let missing = errors
        .iter()
        .find(|error| error.source.ends_with("missing/manifest.toml"))
        .unwrap_or_else(|| panic!("{errors:?}"));
    assert!(
        missing.message.contains("config schema") && missing.message.contains("absent.json"),
        "{}",
        missing.message
    );
    #[cfg(unix)]
    {
        let linked_error = errors
            .iter()
            .find(|error| error.source.ends_with("linked/manifest.toml"))
            .unwrap_or_else(|| panic!("{errors:?}"));
        assert!(
            linked_error.message.contains("symbolic link"),
            "{}",
            linked_error.message
        );
    }
}

#[derive(Default)]
struct RecordingSink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl EntrySink for RecordingSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

fn scope(session: &str, agent: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: agent.to_string(),
        parent_session_id: Some("parent-1".to_string()),
        agent_kind: AgentKind::Subagent,
        model: Some("model-a".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary {
            active: 1,
            queued: 2,
        },
        host: BTreeMap::from([
            ("permission_mode".to_string(), json!("ask")),
            ("plan_mode".to_string(), json!(true)),
        ]),
    }
}

const LIFECYCLE_SCOPE_SCRIPT: &str = r#"
loom.on("session_start", function(ev, ctx)
  loom.append_entry{ namespace = "life", data = {
    stage = "start",
    reason = ev.reason,
    session_id = ev.session_id,
    scope_session = ev.scope and ev.scope.session_id,
    agent_id = ev.agent_id,
    scope_agent = ev.scope and ev.scope.agent_id,
    ctx_session = ctx.session_id,
    ctx_agent = ctx.agent_id,
    ctx_scope_session = ctx.scope and ctx.scope.session_id,
    ctx_scope_agent = ctx.scope and ctx.scope.agent_id,
    ctx_config = type(ctx.config),
  } }
end)
loom.register_tool{ name = "probe", execute = function(args, ctx)
  return tostring(ctx.session_id) .. ":" .. tostring(ctx.agent_id) .. ":" .. tostring(ctx.scope.session_id)
end }
"#;

#[test]
fn session_scope_and_id_flow_through_lifecycle_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "life.lua", LIFECYCLE_SCOPE_SCRIPT);
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let options = ExtensionOptions::default()
        .with_entry_sink(sink_dyn)
        .with_workspace_trusted(true)
        .with_session_id("sess-event")
        .with_scope(scope("sess-scope", "agent-a"));
    let host = ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), options);
    assert!(host.current().load_errors().is_empty());
    let initial = sink.entries();
    assert_eq!(initial.len(), 1, "{initial:?}");
    assert_eq!(
        initial[0].1,
        json!({
            "stage": "start",
            "reason": "initial",
            "session_id": "sess-event",
            "scope_session": "sess-scope",
            "agent_id": "agent-a",
            "scope_agent": "agent-a",
            "ctx_session": "sess-scope",
            "ctx_agent": "agent-a",
            "ctx_scope_session": "sess-scope",
            "ctx_scope_agent": "agent-a",
            "ctx_config": "table",
        })
    );

    let tool = host
        .current()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "probe")
        .unwrap();
    let result = futures::executor::block_on(tool.execute(
        json!({}),
        loom_core::ToolContext {
            call_id: "c1".to_string(),
            tool_name: "probe".to_string(),
            cancel: loom_core::CancellationToken::new(),
            updates: None,
            nested_depth: 0,
        },
    ));
    assert_eq!(text_result(&result), "sess-scope:agent-a:sess-scope");

    host.set_session_scope("sess-2".to_string(), scope("sess-b", "agent-b"));
    host.session_start(SessionStartReason::Reload).unwrap();
    let after_manual = sink.entries();
    let manual = after_manual.last().unwrap();
    assert_eq!(manual.1["reason"], "reload");
    assert_eq!(manual.1["session_id"], "sess-2");
    assert_eq!(manual.1["scope_session"], "sess-b");
    assert_eq!(manual.1["agent_id"], "agent-b");
    assert_eq!(manual.1["ctx_agent"], "agent-b");

    let v2 = LIFECYCLE_SCOPE_SCRIPT.replace("stage = \"start\"", "stage = \"start2\"");
    write_script(dir.path(), "life.lua", &v2);
    assert!(host.reload_if_changed());
    let after_reload = sink.entries();
    let reloaded = after_reload.last().unwrap();
    assert_eq!(reloaded.1["stage"], "start2");
    assert_eq!(reloaded.1["reason"], "reload");
    assert_eq!(reloaded.1["session_id"], "sess-2");
    assert_eq!(reloaded.1["scope_session"], "sess-b");
    assert_eq!(reloaded.1["ctx_agent"], "agent-b");

    host.session_shutdown(SessionShutdownReason::Shutdown)
        .unwrap();
    drop(host);
}
