use std::collections::BTreeMap;
use std::path::Path;

use loom_ext::{
    AgentKind, BackgroundWorkSummary, ExecutionScope, ExtensionHostFactory, ExtensionHostRequest,
    ExtensionRuntimeHost, HostCapabilities, SessionStartReason,
};
use loom_layout::WorkspaceLayout;
use loom_script::LoomScriptHostFactory;

fn scope(session: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: session.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: None,
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    }
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn tool_script(tool_name: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{tool_name}",
  description = "Factory test tool",
  schema = {{ type = "object", properties = {{}} }},
  execute = function() return "{tool_name}" end,
}}

loom.register_command{{
  name = "factory_cmd",
  execute = function(args) return "cmd:" .. args end,
}}
"#
    )
}

fn tool_names(host: &dyn ExtensionRuntimeHost) -> Vec<String> {
    host.snapshot()
        .tools()
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

#[tokio::test]
async fn factory_round_trips_create_preview_reload_and_scoped_views() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", &tool_script("lua_tool"));
    let layout = WorkspaceLayout::new(dir.path(), ".loom");
    let request =
        ExtensionHostRequest::new(layout, scope("session-1"), HostCapabilities::standard())
            .with_workspace_trusted(true)
            .with_session_id("session-1");

    let factory = LoomScriptHostFactory::new();
    let preview = factory.preview(&request).unwrap();
    assert_eq!(
        preview
            .tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec!["lua_tool"]
    );

    let host = factory.create(request.clone()).unwrap();
    assert_eq!(tool_names(host.as_ref()), vec!["lua_tool"]);
    assert!(host.load_errors().is_empty(), "{:?}", host.load_errors());
    assert!(!host.extensions().is_empty());
    assert!(
        host.commands()
            .iter()
            .any(|command| command.name == "factory_cmd")
    );
    let scoped = host.scoped(scope("session-1"));
    assert_eq!(
        scoped
            .tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec!["lua_tool"]
    );
    assert_eq!(
        host.run_command_scoped("factory_cmd", "hi", scope("session-1"))
            .await
            .unwrap()
            .as_deref(),
        Some("cmd:hi")
    );

    host.session_start(SessionStartReason::Initial).unwrap();
    host.set_session_scope("session-2".to_string(), scope("session-2"));
    host.clear_ephemeral();

    let generation = host.generation();
    write_script(dir.path(), "ext.lua", &tool_script("lua_tool_two"));
    assert!(host.reload_if_changed());
    assert!(host.generation() > generation);
    assert_eq!(tool_names(host.as_ref()), vec!["lua_tool_two"]);

    let before_reload = host.generation();
    let snapshot = host.reload();
    assert!(snapshot.generation().get() > before_reload);
    assert_eq!(
        snapshot
            .tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>(),
        vec!["lua_tool_two"]
    );
    assert_eq!(host.generation(), snapshot.generation().get());
    assert!(!host.reload_if_changed());
}
