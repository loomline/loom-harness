use loom_layout::WorkspaceLayout;
use std::path::Path;

use loom_script::{ExtensionHost, ExtensionOptions};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn write_file(path: &Path, source: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, source).unwrap();
}

fn tool_source(name: &str) -> String {
    format!(
        "loom.register_tool{{ name = \"{name}\", execute = function() return \"{name}\" end }}\n"
    )
}

fn trusted() -> ExtensionOptions {
    ExtensionOptions::default().with_workspace_trusted(true)
}

fn tool_names(host: &ExtensionHost) -> Vec<String> {
    host.current()
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

#[test]
fn default_options_do_not_load_untrusted_workspace_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config");
    write_file(
        &config_dir.join("extensions/user.lua"),
        &tool_source("user_tool"),
    );
    write_script(dir.path(), "workspace.lua", &tool_source("workspace_tool"));

    let untrusted = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom").with_config_dir(config_dir.clone()),
        ExtensionOptions::default(),
    );
    assert!(untrusted.current().load_errors().is_empty());
    assert_eq!(tool_names(&untrusted), vec!["user_tool".to_string()]);

    let trusted = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom").with_config_dir(config_dir),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let names = tool_names(&trusted);
    assert_eq!(
        names,
        vec!["user_tool".to_string(), "workspace_tool".to_string()]
    );

    let default_load = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default(),
    );
    assert!(tool_names(&default_load).is_empty());
}

#[test]
fn script_error_discards_partial_registrations() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "partial.lua",
        &format!("{}error(\"boom\")", tool_source("ghost_tool")),
    );
    let host =
        ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), trusted());
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("boom"), "{errors:?}");
    assert!(set.tools().is_empty(), "{:?}", tool_names(&host));
    let info = set.extensions();
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].errors.len(), 1);
    assert!(info[0].errors[0].message.contains("boom"));
}

#[test]
fn loose_script_names_with_disallowed_characters_are_sanitized() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "my.tool.lua", &tool_source("dotted_tool"));
    let host =
        ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), trusted());
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(tool_names(&host), vec!["dotted_tool".to_string()]);
    let infos = set.extensions();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].id, "my_tool");
    assert_eq!(infos[0].name, "my_tool");
    assert!(infos[0].source.ends_with("my.tool.lua"));
    assert_eq!(infos[0].version, "0.0.0");
}

#[test]
fn sanitized_loose_script_name_collisions_get_deterministic_unique_ids() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "my.tool.lua", &tool_source("tool_a"));
    write_script(dir.path(), "my_tool.lua", &tool_source("tool_b"));
    let host =
        ExtensionHost::load_with_layout(WorkspaceLayout::new(dir.path(), ".loom"), trusted());
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let mut names = tool_names(&host);
    names.sort();
    assert_eq!(names, vec!["tool_a".to_string(), "tool_b".to_string()]);
    let ids: Vec<String> = set.extensions().into_iter().map(|info| info.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"my_tool".to_string()), "{ids:?}");
    assert_ne!(ids[0], ids[1], "{ids:?}");
}
