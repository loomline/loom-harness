use std::path::{Path, PathBuf};

use loom_core::ErrorKind;
use loom_layout::WorkspaceLayout;
use loom_runtime::mcp::{McpManager, project_mcp_config_path, user_mcp_config_path};
use serde_json::{Value, json};
use tempfile::tempdir;

const FAKE_SERVER: &str = include_str!("fixtures/fake_mcp.py");

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    user_dir: PathBuf,
    script: String,
}

fn fixture() -> Fixture {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    let script = user_dir.join("fake_mcp.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    Fixture {
        _dir: dir,
        workspace,
        user_dir,
        script: script.to_string_lossy().into_owned(),
    }
}

impl Fixture {
    fn layout(&self) -> WorkspaceLayout {
        WorkspaceLayout::new(&self.workspace, "host-state").with_config_dir(&self.user_dir)
    }

    fn write_fake_config(&self) {
        write_json(
            &user_mcp_config_path(&self.user_dir),
            &json!({
                "mcpServers": {
                    "fake": {"command": "python3", "args": [self.script]}
                }
            }),
        );
    }
}

#[tokio::test]
async fn mcp_command_reports_status_and_edits_user_config() {
    let f = fixture();
    f.write_fake_config();
    let mut manager = McpManager::new(f.layout(), false).unwrap();
    let config_path = user_mcp_config_path(&f.user_dir);

    let listed = manager.handle_command("").await.unwrap();
    assert!(
        listed
            .output
            .contains("fake: connected (tools: 2, resources: 1)"),
        "{}",
        listed.output
    );
    assert!(listed.changed);
    let explicit_list = manager.handle_command("list").await.unwrap();
    assert!(explicit_list.output.contains("fake: connected"));

    let disabled = manager.handle_command("disable fake").await.unwrap();
    assert!(
        disabled.output.contains("disabled MCP server `fake`"),
        "{}",
        disabled.output
    );
    assert!(disabled.output.contains("fake: disabled"));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["fake"]["disabled"], true);
    assert_eq!(raw["mcpServers"]["fake"]["command"], "python3");
    assert!(manager.statuses()[0].disabled);
    assert!(manager.tools().is_empty());
    assert!(manager.groups().is_empty());

    let enabled = manager.handle_command("enable fake").await.unwrap();
    assert!(enabled.output.contains("enabled MCP server `fake`"));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["fake"].get("disabled").is_none());
    assert!(
        manager
            .handle_command("list")
            .await
            .unwrap()
            .output
            .contains("fake: connected")
    );

    let add_json = format!(r#"{{"command":"python3","args":["{}"]}}"#, f.script);
    let added = manager
        .handle_command(&format!("add other {add_json}"))
        .await
        .unwrap();
    assert!(
        added.output.contains("added MCP server `other`"),
        "{}",
        added.output
    );
    assert!(
        added.output.contains("other: connected"),
        "{}",
        added.output
    );

    let replaced = manager
        .handle_command(&format!("add other {add_json}"))
        .await
        .unwrap();
    assert!(replaced.output.contains("replaced MCP server `other`"));

    let removed = manager.handle_command("remove other").await.unwrap();
    assert!(removed.output.contains("removed MCP server `other`"));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(raw["mcpServers"].get("other").is_none());
    assert_eq!(raw["mcpServers"]["fake"]["command"], "python3");

    let missing_remove = manager.handle_command("remove missing").await.unwrap_err();
    assert!(missing_remove.message.contains("unknown MCP server"));
    let missing_disable = manager.handle_command("disable missing").await.unwrap_err();
    assert!(missing_disable.message.contains("unknown MCP server"));

    let bad_add = manager
        .handle_command(r#"add bad {"args":["x"]}"#)
        .await
        .unwrap_err();
    assert_eq!(bad_add.kind, ErrorKind::Config);
    assert!(bad_add.message.contains("bad"));
    assert!(bad_add.message.contains("command"));
    let bad_json = manager
        .handle_command("add bad {not json")
        .await
        .unwrap_err();
    assert_eq!(bad_json.kind, ErrorKind::Config);
    assert!(bad_json.message.contains("bad"));

    let unknown = manager.handle_command("bogus").await.unwrap_err();
    assert_eq!(unknown.kind, ErrorKind::Config);
    assert!(unknown.message.contains("unknown /mcp subcommand"));
}

#[tokio::test]
async fn mcp_command_remove_project_only_server_reports_nothing_removed() {
    let f = fixture();
    let layout = f.layout();
    write_json(
        &project_mcp_config_path(&layout),
        &json!({"mcpServers": {"proj": {"command": "python3", "args": [f.script]}}}),
    );
    let mut manager = McpManager::new(layout, true).unwrap();
    let status = manager.handle_command("list").await.unwrap();
    assert!(
        status.output.contains("proj: connected"),
        "{}",
        status.output
    );

    let removed = manager.handle_command("remove proj").await.unwrap();
    assert!(
        removed.output.contains("nothing removed"),
        "{}",
        removed.output
    );
    assert!(removed.output.contains("project config"));
    assert!(!removed.changed);
    assert_eq!(manager.statuses()[0].name, "proj");
}

#[tokio::test]
async fn mcp_disable_updates_trusted_project_config_entry() {
    let f = fixture();
    let layout = f.layout();
    let project_path = project_mcp_config_path(&layout);
    assert_eq!(
        project_path,
        f.workspace.join("host-state").join("mcp.json")
    );
    write_json(
        &project_path,
        &json!({"mcpServers": {"fake": {"command": "python3", "args": [f.script]}}}),
    );
    let mut manager = McpManager::new(layout, true).unwrap();

    let disabled = manager.handle_command("disable fake").await.unwrap();
    assert!(disabled.output.contains("disabled MCP server `fake`"));
    assert!(manager.statuses()[0].disabled);
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&project_path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["fake"]["disabled"], true);
    assert!(!user_mcp_config_path(&f.user_dir).exists());

    let enabled = manager.handle_command("enable fake").await.unwrap();
    assert!(enabled.output.contains("enabled MCP server `fake`"));
    assert!(!manager.statuses()[0].disabled);
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&project_path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["fake"].get("disabled").is_none());
}

#[tokio::test]
async fn mcp_add_validates_namespace_across_user_and_project_configs() {
    let f = fixture();
    let layout = f.layout();
    write_json(
        &project_mcp_config_path(&layout),
        &json!({"mcpServers": {"a-b": {"command": "never-runs", "disabled": true}}}),
    );
    let mut manager = McpManager::new(layout.clone(), true).unwrap();
    let user_path = user_mcp_config_path(&f.user_dir);
    let add_json = format!(r#"{{"command":"python3","args":["{}"]}}"#, f.script);

    let error = manager
        .handle_command(&format!("add a_b {add_json}"))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error}");
    assert!(error.message.contains("collide"), "{error}");
    assert!(
        error.message.contains("a-b") && error.message.contains("a_b"),
        "{error}"
    );
    assert!(
        !user_path.exists(),
        "rejected add must not create user mcp.json"
    );
    let fresh = McpManager::new(layout, true).unwrap();
    assert!(fresh.settings().servers.contains_key("a-b"));
    assert!(!fresh.settings().servers.contains_key("a_b"));

    // A reload failure after the write restores the previous user file instead
    // of leaving merged config that breaks future sessions.
    let previous = br#"{"mcpServers":{"broken":{"args":["x"]}}}"#;
    std::fs::write(&user_path, previous).unwrap();
    let error = manager
        .handle_command(&format!("add ok {add_json}"))
        .await
        .unwrap_err();
    assert!(error.message.contains("broken"), "{error}");
    assert_eq!(
        std::fs::read(&user_path).unwrap(),
        previous,
        "failed reload must roll back the user config write"
    );
}

#[tokio::test]
async fn mcp_remove_restores_user_config_when_reload_fails() {
    let f = fixture();
    f.write_fake_config();
    let layout = f.layout();
    write_json(
        &project_mcp_config_path(&layout),
        &json!({"mcpServers": {"proj": {"command": "python3", "args": [f.script]}}}),
    );
    let mut manager = McpManager::new(layout.clone(), true).unwrap();
    let config_path = user_mcp_config_path(&f.user_dir);
    let before = std::fs::read(&config_path).unwrap();

    std::fs::write(project_mcp_config_path(&layout), "{not json").unwrap();
    let error = manager.handle_command("remove fake").await.unwrap_err();
    assert!(
        error.message.contains("failed to parse MCP config"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(&config_path).unwrap(),
        before,
        "failed reload must restore the user config file"
    );
}

#[tokio::test]
async fn mcp_reload_command_reads_updated_config_files() {
    let f = fixture();
    f.write_fake_config();
    let mut manager = McpManager::new(f.layout(), false).unwrap();
    assert!(
        manager
            .handle_command("list")
            .await
            .unwrap()
            .output
            .contains("fake: connected")
    );

    write_json(
        &user_mcp_config_path(&f.user_dir),
        &json!({"mcpServers": {"fake": {"command": "never-runs", "disabled": true}}}),
    );
    let reloaded = manager.handle_command("reload").await.unwrap();
    assert!(reloaded.changed);
    assert!(
        reloaded
            .output
            .contains(&user_mcp_config_path(&f.user_dir).display().to_string()),
        "{}",
        reloaded.output
    );
    assert!(
        reloaded.output.contains("fake: disabled"),
        "{}",
        reloaded.output
    );
    assert!(manager.tools().is_empty());
}

#[tokio::test]
async fn commands_handle_missing_user_config_dir() {
    let f = fixture();
    let layout = WorkspaceLayout::new(&f.workspace, "host-state");
    write_json(
        &project_mcp_config_path(&layout),
        &json!({
            "mcpServers": {
                "proj": {"command": "never-runs", "disabled": true}
            }
        }),
    );
    let mut manager = McpManager::new(layout, true).unwrap();
    assert_eq!(manager.user_config_path(), None);
    assert!(manager.status_text().contains("proj: disabled"));

    let add_json = format!(r#"{{"command":"python3","args":["{}"]}}"#, f.script);
    let error = manager
        .handle_command(&format!("add extra {add_json}"))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("no user config directory"));

    let removed = manager.handle_command("remove proj").await.unwrap();
    assert!(removed.output.contains("nothing removed"));
    assert!(!removed.changed);

    let disabled = manager.handle_command("disable proj").await.unwrap();
    assert!(disabled.output.contains("disabled MCP server `proj`"));
    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(project_mcp_config_path(manager.layout())).unwrap(),
    )
    .unwrap();
    assert_eq!(raw["mcpServers"]["proj"]["disabled"], true);
}
