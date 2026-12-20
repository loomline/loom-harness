use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use loom_ext::{
    AgentKind, BackgroundWorkSummary, EventKind, ExecutionScope, ExtensionHostRequest,
    HostCapabilities,
};
use loom_layout::WorkspaceLayout;
use loom_runtime::extensions::SessionExtensions;
use loom_script::LoomScriptHostFactory;

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn bundled_goal_extension_loads_and_registers_surfaces_without_coding_agent() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions/loom-goal");
    let installed = config_dir.join("extensions/loom-goal");
    copy_dir(&source, &installed);

    let layout = WorkspaceLayout::new(&workspace, ".goal-state").with_config_dir(&config_dir);
    let scope = ExecutionScope {
        session_id: "goal-smoke".to_string(),
        agent_id: "main".to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: Some("goal-model".to_string()),
        trigger: Some("user".to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    };
    let request = ExtensionHostRequest::new(layout, scope, HostCapabilities::standard())
        .with_workspace_trusted(false);
    let session =
        SessionExtensions::load(Some(Arc::new(LoomScriptHostFactory::new())), request).unwrap();

    assert!(session.is_enabled());
    assert!(
        session.load_errors().is_empty(),
        "{:?}",
        session.load_errors()
    );
    let infos = session.extensions();
    assert_eq!(infos.len(), 1, "{infos:?}");
    assert_eq!(infos[0].name, "loom-goal");
    assert!(infos[0].errors.is_empty(), "{:?}", infos[0].errors);

    let snapshot = session.snapshot().expect("goal snapshot");
    let tools: Vec<String> = snapshot
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for expected in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            tools.iter().any(|name| name == expected),
            "missing tool {expected}: {tools:?}"
        );
    }
    let commands: Vec<String> = snapshot
        .command_infos()
        .iter()
        .map(|command| command.name.clone())
        .collect();
    assert!(
        commands.iter().any(|name| name == "goal"),
        "missing goal command: {commands:?}"
    );
    assert!(
        !snapshot.hooks().is_empty(),
        "goal extension should register its request_context hook"
    );
    assert!(
        !snapshot.event_handlers(EventKind::SessionStart).is_empty(),
        "goal extension should register its session_start handler"
    );
    assert!(
        !snapshot.settled_handlers().is_empty(),
        "goal extension should register its settled handler"
    );
}
