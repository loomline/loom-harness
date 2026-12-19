use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::Arc;

use loom_core::{CancellationToken, ContentBlock, Tool, ToolContext, ToolResult};
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::json;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn write_package(workspace: &Path, dir_name: &str, manifest: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions").join(dir_name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("manifest.toml"), manifest).unwrap();
    std::fs::write(dir.join("main.lua"), source).unwrap();
}

fn tool_source(tool: &str, return_value: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{tool}",
  execute = function() return "{return_value}" end,
}}
"#
    )
}

fn shared_and_tool(prefix: &str) -> String {
    format!(
        "{}{}",
        tool_source(&format!("{prefix}_tool"), prefix),
        tool_source("shared", prefix)
    )
}

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

async fn tool_names(set: &loom_script::ExtensionSet) -> Vec<String> {
    set.tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

async fn run_tool(set: &loom_script::ExtensionSet, name: &str) -> String {
    let tool: Arc<dyn Tool> = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    let result = tool.execute(json!({}), tool_ctx(name)).await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

#[tokio::test]
async fn dependency_and_order_metadata_override_discovery_sequence() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "a_app",
        "name = \"app\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\ndepends_on = [\"base\"]\norder = -10\n",
        &shared_and_tool("app"),
    );
    write_package(
        dir.path(),
        "z_base",
        "name = \"base\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\norder = 100\n",
        &shared_and_tool("base"),
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        tool_names(&set).await,
        vec!["base_tool", "app_tool", "shared"]
    );
    assert_eq!(run_tool(&set, "shared").await, "app");
}

#[tokio::test]
async fn order_field_groups_with_existing_sequence_tie_breaker() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "a_middle",
        "name = \"middle\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\norder = 1\n",
        &tool_source("middle_tool", "middle"),
    );
    write_package(
        dir.path(),
        "b_last",
        "name = \"last\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\norder = 5\n",
        &tool_source("last_tool", "last"),
    );
    write_package(
        dir.path(),
        "c_default",
        "name = \"default\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        &tool_source("default_tool", "default"),
    );
    write_package(
        dir.path(),
        "d_first",
        "name = \"first\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\norder = -2\n",
        &tool_source("first_tool", "first"),
    );
    write_package(
        dir.path(),
        "e_tie_z",
        "name = \"z_tie\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\norder = 2\n",
        &tool_source("z_tie_tool", "z_tie"),
    );
    write_package(
        dir.path(),
        "f_tie_a",
        "name = \"a_tie\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\norder = 2\n",
        &tool_source("a_tie_tool", "a_tie"),
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        tool_names(&set).await,
        vec![
            "first_tool",
            "default_tool",
            "middle_tool",
            "z_tie_tool",
            "a_tie_tool",
            "last_tool",
        ]
    );
}

#[tokio::test]
async fn missing_dependency_and_dependents_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "app",
        "name = \"app\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\ndepends_on = [\"ghost\"]\n",
        &tool_source("app_tool", "app"),
    );
    write_package(
        dir.path(),
        "down",
        "name = \"down\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\ndepends_on = [\"app\"]\n",
        &tool_source("down_tool", "down"),
    );
    write_package(
        dir.path(),
        "ok",
        "name = \"ok\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        &tool_source("ok_tool", "ok"),
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    let app_error = errors
        .iter()
        .find(|error| Path::new(&error.source).ends_with("app/manifest.toml"))
        .unwrap_or_else(|| panic!("missing app error: {errors:?}"));
    assert!(
        app_error.message.contains("missing dependency"),
        "{}",
        app_error.message
    );
    assert!(app_error.message.contains("ghost"), "{}", app_error.message);
    let down_error = errors
        .iter()
        .find(|error| Path::new(&error.source).ends_with("down/manifest.toml"))
        .unwrap_or_else(|| panic!("missing down error: {errors:?}"));
    assert!(
        down_error.message.contains("missing dependency"),
        "{}",
        down_error.message
    );
    assert!(down_error.message.contains("app"), "{}", down_error.message);
    assert_eq!(tool_names(&set).await, vec!["ok_tool"]);
}

#[tokio::test]
async fn dependency_cycles_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "a",
        "name = \"a\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\ndepends_on = [\"b\"]\n",
        &tool_source("a_tool", "a"),
    );
    write_package(
        dir.path(),
        "b",
        "name = \"b\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\ndepends_on = [\"a\"]\n",
        &tool_source("b_tool", "b"),
    );
    write_package(
        dir.path(),
        "c",
        "name = \"c\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\ndepends_on = [\"a\"]\n",
        &tool_source("c_tool", "c"),
    );
    write_package(
        dir.path(),
        "ok",
        "name = \"ok\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        &tool_source("ok_tool", "ok"),
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 3, "{errors:?}");
    for dir_name in ["a", "b", "c"] {
        let error = errors
            .iter()
            .find(|error| Path::new(&error.source).ends_with(format!("{dir_name}/manifest.toml")))
            .unwrap_or_else(|| panic!("missing error for {dir_name}: {errors:?}"));
        assert!(
            error.message.contains("cycle"),
            "{dir_name}: {}",
            error.message
        );
    }
    assert_eq!(tool_names(&set).await, vec!["ok_tool"]);
}

#[tokio::test]
async fn no_metadata_preserves_existing_discovery_order_and_overrides() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "zzz.lua", &shared_and_tool("script"));
    write_package(
        dir.path(),
        "aaa",
        "name = \"pkg\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        &shared_and_tool("pkg"),
    );
    let explicit = tempfile::tempdir().unwrap();
    std::fs::write(
        explicit.path().join("manifest.toml"),
        "name = \"explicit\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
    )
    .unwrap();
    std::fs::write(
        explicit.path().join("main.lua"),
        shared_and_tool("explicit"),
    )
    .unwrap();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_package_dirs(vec![explicit.path().to_path_buf()])
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        tool_names(&set).await,
        vec!["script_tool", "pkg_tool", "explicit_tool", "shared",]
    );
    assert_eq!(run_tool(&set, "shared").await, "explicit");
}
