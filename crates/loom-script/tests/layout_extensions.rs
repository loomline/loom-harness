use loom_layout::WorkspaceLayout;
use loom_script::{ExtensionHost, ExtensionOptions};

#[test]
fn custom_state_dir_layout_discovers_project_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let ext = dir.path().join(".custom/extensions");
    std::fs::create_dir_all(&ext).unwrap();
    std::fs::write(
        ext.join("ext.lua"),
        r#"loom.register_tool{ name = "custom_tool", description = "custom", schema = { type = "object" }, execute = function(args, ctx) return "custom" end }"#,
    )
    .unwrap();
    let layout = WorkspaceLayout::new(dir.path(), ".custom");
    let host = ExtensionHost::load_with_layout(
        layout,
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let names: Vec<String> = set
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(names.contains(&"custom_tool".to_string()), "{names:?}");
    std::fs::create_dir_all(dir.path().join(".loom/extensions")).unwrap();
    std::fs::write(
        dir.path().join(".loom/extensions/ignored.lua"),
        r#"loom.register_tool{ name = "ignored_tool", execute = function() return "" end }"#,
    )
    .unwrap();
    assert!(!host.reload_if_changed());
    assert!(
        !host
            .current()
            .tools()
            .iter()
            .any(|tool| tool.name() == "ignored_tool")
    );
}

#[test]
fn explicit_script_dirs_replace_layout_roots() {
    let dir = tempfile::tempdir().unwrap();
    let default_ext = dir.path().join(".loom/extensions");
    let custom_ext = dir.path().join("custom-scripts");
    std::fs::create_dir_all(&default_ext).unwrap();
    std::fs::create_dir_all(&custom_ext).unwrap();
    std::fs::write(
        default_ext.join("default.lua"),
        r#"loom.register_tool{ name = "default_tool", execute = function() return "" end }"#,
    )
    .unwrap();
    std::fs::write(
        custom_ext.join("custom.lua"),
        r#"loom.register_tool{ name = "explicit_tool", execute = function() return "" end }"#,
    )
    .unwrap();
    let layout = WorkspaceLayout::new(dir.path(), ".loom");
    let host = ExtensionHost::load_with_layout(
        layout,
        ExtensionOptions::default()
            .with_workspace_trusted(true)
            .with_script_dirs(vec![custom_ext]),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let names: Vec<String> = set
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, vec!["explicit_tool"]);
}
