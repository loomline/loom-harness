use loom_layout::WorkspaceLayout;
use std::path::{Path, PathBuf};

use loom_core::{CancellationToken, ContentBlock, ToolContext};
use loom_script::{ExtensionCapabilities, ExtensionHost, ExtensionOptions};
use serde_json::json;
use tempfile::TempDir;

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

fn tool_source(name: &str, output: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{name}",
  execute = function(args, ctx) return "{output}" end,
}}
"#
    )
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

fn load_host(source_workspace: &TempDir) -> ExtensionHost {
    ExtensionHost::load_with_layout(
        WorkspaceLayout::new(source_workspace.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    )
}

#[test]
fn capabilities_supports_valid_and_malformed_requirements() {
    let caps = ExtensionCapabilities::new()
        .with_modes(["plan"])
        .with_skills(["skill-a"])
        .with_features(["feature-x"])
        .with_tools(["tool-z"]);
    assert!(caps.supports("mode:plan"));
    assert!(caps.supports("skill:skill-a"));
    assert!(caps.supports("feature:feature-x"));
    assert!(caps.supports("tool:tool-z"));
    assert!(!caps.supports("mode:other"));
    assert!(!caps.supports("skill:plan"));
    assert!(!caps.supports("mode"));
    assert!(!caps.supports(":plan"));
    assert!(!caps.supports("mode:"));
    assert!(!caps.supports("unknown:plan"));
    assert!(!caps.supports(""));

    let literal = ExtensionCapabilities {
        modes: vec!["plan".to_string()],
        ..Default::default()
    };
    assert_eq!(literal, ExtensionCapabilities::new().with_modes(["plan"]));
    assert_eq!(
        ExtensionCapabilities::default(),
        ExtensionCapabilities::new()
    );
}

#[tokio::test]
async fn package_with_satisfied_requirements_loads_in_order() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "top.lua",
        &format!(
            "{}{}",
            tool_source("top_tool", "top"),
            tool_source("shared", "top")
        ),
    );
    write_package(
        dir.path(),
        "alpha",
        "name = \"alpha\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        "main.lua",
        &format!(
            "{}{}",
            tool_source("alpha_tool", "alpha"),
            tool_source("shared", "alpha")
        ),
    );
    write_package(
        dir.path(),
        "beta",
        "name = \"beta\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\", \"mode:plan\", \"feature:x\"]\nentry = \"scripts/beta.lua\"\n",
        "scripts/beta.lua",
        &format!(
            "{}{}",
            tool_source("beta_tool", "beta"),
            tool_source("shared", "beta")
        ),
    );
    let caps = ExtensionCapabilities::new()
        .with_modes(["plan"])
        .with_features(["x"]);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_capabilities(caps)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, vec!["top_tool", "alpha_tool", "beta_tool", "shared"]);
    let shared = tools.iter().find(|t| t.name() == "shared").unwrap().clone();
    let result = shared.execute(json!({}), tool_ctx("shared")).await;
    assert_eq!(text_of(&result), "beta");
    let beta = tools
        .iter()
        .find(|t| t.name() == "beta_tool")
        .unwrap()
        .clone();
    let result = beta.execute(json!({}), tool_ctx("beta_tool")).await;
    assert_eq!(text_of(&result), "beta");
}

#[tokio::test]
async fn unsatisfied_requirement_skips_package_and_records_error() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "top.lua", &tool_source("top_tool", "top"));
    write_package(
        dir.path(),
        "gated",
        "name = \"gated\"\nversion = \"0.1.0\"\nrequires = [\"mode:plan\", \"tool:register\"]\n",
        "main.lua",
        &tool_source("gated_tool", "gated"),
    );

    let host = load_host(&dir);
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].message.contains("missing requirement: mode:plan"),
        "{errors:?}"
    );
    assert!(errors[0].source.contains("manifest.toml"), "{errors:?}");
    let names: Vec<String> = set.tools().iter().map(|t| t.name().to_string()).collect();
    assert_eq!(names, vec!["top_tool".to_string()]);

    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_capabilities(ExtensionCapabilities::new().with_modes(["plan"]))
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let names: Vec<String> = set.tools().iter().map(|t| t.name().to_string()).collect();
    assert_eq!(names, vec!["top_tool", "gated_tool"]);
}

#[tokio::test]
async fn malformed_manifests_and_invalid_entries_are_recorded() {
    let dir = tempfile::tempdir().unwrap();
    // A subdirectory without a manifest is not a package and is ignored.
    write_file(
        &ext_dir(dir.path()).join("not_a_package").join("other.lua"),
        &tool_source("ignored_tool", "ignored"),
    );
    write_package(
        dir.path(),
        "bad_toml",
        "this is not = [ valid toml",
        "main.lua",
        &tool_source("bad_toml_tool", "x"),
    );
    write_package(
        dir.path(),
        "bad_field",
        "name = \"bad_field\"\nversion = \"0.1.0\"\nentry = 5\n",
        "main.lua",
        &tool_source("bad_field_tool", "x"),
    );
    write_package(
        dir.path(),
        "traversal",
        "name = \"traversal\"\nversion = \"0.1.0\"\nentry = \"../escape.lua\"\n",
        "main.lua",
        &tool_source("traversal_tool", "x"),
    );
    write_package(
        dir.path(),
        "absolute",
        "name = \"absolute\"\nversion = \"0.1.0\"\nentry = \"/tmp/absolute.lua\"\n",
        "main.lua",
        &tool_source("absolute_tool", "x"),
    );
    write_package(
        dir.path(),
        "missing_entry",
        "name = \"missing_entry\"\nversion = \"0.1.0\"\nentry = \"nope.lua\"\n",
        "main.lua",
        &tool_source("missing_entry_tool", "x"),
    );
    write_package(
        dir.path(),
        "missing_default",
        "name = \"missing_default\"\nversion = \"0.1.0\"\n",
        "other.lua",
        &tool_source("missing_default_tool", "x"),
    );
    write_package(
        dir.path(),
        "good",
        "name = \"good\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        "main.lua",
        &tool_source("good_tool", "good"),
    );

    let host = load_host(&dir);
    let set = host.current();
    let errors = set.load_errors();
    assert_eq!(errors.len(), 6, "{errors:?}");
    let has_error = |needle: &str| errors.iter().any(|e| e.message.contains(needle));
    assert_eq!(
        errors
            .iter()
            .filter(|e| e.message.contains("invalid extension manifest:"))
            .count(),
        4,
        "{errors:?}"
    );
    assert!(has_error("invalid relative path"), "{errors:?}");
    assert!(has_error("missing entry script:"), "{errors:?}");
    assert_eq!(
        errors
            .iter()
            .filter(|e| e.message.contains("missing entry script:"))
            .count(),
        2,
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.source.contains("bad_toml") && e.source.contains("manifest.toml")),
        "{errors:?}"
    );
    let names: Vec<String> = set.tools().iter().map(|t| t.name().to_string()).collect();
    assert_eq!(names, vec!["good_tool".to_string()]);
    let good = set.tools()[0].clone();
    assert_eq!(
        text_of(&good.execute(json!({}), tool_ctx("good_tool")).await),
        "good"
    );
}

#[tokio::test]
async fn reload_picks_up_manifest_and_package_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "gated",
        "name = \"gated\"\nversion = \"0.1.0\"\nrequires = [\"mode:other\", \"tool:register\"]\nentry = \"missing.lua\"\n",
        "main.lua",
        &tool_source("gated_tool", "v1"),
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_capabilities(ExtensionCapabilities::new().with_modes(["plan"]))
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert_eq!(set.generation(), 1);
    let errors = set.load_errors();
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]
            .message
            .contains("missing requirement: mode:other")
    );
    assert!(set.tools().is_empty());
    assert!(!host.reload_if_changed());

    // Satisfying the requirement and fixing the entry path triggers a reload.
    write_file(
        &ext_dir(dir.path()).join("gated").join("manifest.toml"),
        "name = \"gated\"\nversion = \"0.1.0\"\nrequires = [\"mode:plan\", \"tool:register\"]\nentry = \"main.lua\"\n",
    );
    assert!(host.reload_if_changed());
    let set = host.current();
    assert_eq!(set.generation(), 2);
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "gated_tool");
    assert_eq!(
        text_of(&tools[0].execute(json!({}), tool_ctx("gated_tool")).await),
        "v1"
    );
    assert!(!host.reload_if_changed());

    // Editing the package entry script triggers another reload.
    write_file(
        &ext_dir(dir.path()).join("gated").join("main.lua"),
        &tool_source("gated_tool", "v2"),
    );
    assert!(host.reload_if_changed());
    let set = host.current();
    assert_eq!(set.generation(), 3);
    let tools = set.tools();
    assert_eq!(
        text_of(&tools[0].execute(json!({}), tool_ctx("gated_tool")).await),
        "v2"
    );

    // Adding a new package directory also triggers a reload.
    write_package(
        dir.path(),
        "added",
        "name = \"added\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        "main.lua",
        &tool_source("added_tool", "added"),
    );
    assert!(host.reload_if_changed());
    let set = host.current();
    assert_eq!(set.generation(), 4);
    let names: Vec<String> = set.tools().iter().map(|t| t.name().to_string()).collect();
    assert_eq!(
        names,
        vec!["added_tool".to_string(), "gated_tool".to_string()]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_entry_and_directory_loop_are_rejected() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ext = ext_dir(dir.path());
    let outside = dir.path().join("outside.lua");
    write_file(&outside, &tool_source("escaped", "escaped"));
    let pkg = ext.join("pkg");
    write_file(
        &pkg.join("manifest.toml"),
        "name = \"pkg\"\nversion = \"0.1.0\"\nentry = \"link.lua\"\n",
    );
    symlink(&outside, pkg.join("link.lua")).unwrap();
    // A directory symlink loop must not hang fingerprinting or discovery.
    symlink(&ext, ext.join("loop")).unwrap();
    write_script(dir.path(), "top.lua", &tool_source("top", "top"));

    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let names: Vec<String> = set.tools().iter().map(|t| t.name().to_string()).collect();
    assert!(names.contains(&"top".to_string()));
    assert!(!names.contains(&"escaped".to_string()), "names: {names:?}");
    assert!(
        set.load_errors()
            .iter()
            .any(|e| e.message.contains("symbolic link")),
        "load errors: {:?}",
        set.load_errors()
    );
    // Reload/fingerprint must terminate despite the loop.
    assert!(!host.reload_if_changed());
}

#[tokio::test]
async fn manifest_runtime_is_enforced_before_entry_loading() {
    let dir = tempfile::tempdir().unwrap();
    write_package(
        dir.path(),
        "lua_pkg",
        "name = \"lua_pkg\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nruntime = \"lua\"\n",
        "main.lua",
        &tool_source("lua_tool", "lua"),
    );
    write_package(
        dir.path(),
        "default_pkg",
        "name = \"default_pkg\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\n",
        "main.lua",
        &tool_source("default_tool", "default"),
    );
    write_package(
        dir.path(),
        "python_pkg",
        "name = \"python_pkg\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nruntime = \"python\"\n",
        "main.lua",
        &tool_source("python_tool", "python"),
    );
    write_package(
        dir.path(),
        "unknown_pkg",
        "name = \"unknown_pkg\"\nversion = \"0.1.0\"\nrequires = [\"tool:register\"]\nruntime = \"unknown-runtime\"\n",
        "main.lua",
        &tool_source("unknown_tool", "unknown"),
    );

    let host = load_host(&dir);
    let set = host.current();
    let names: Vec<String> = set.tools().iter().map(|t| t.name().to_string()).collect();
    assert_eq!(
        names,
        vec!["default_tool".to_string(), "lua_tool".to_string()]
    );
    let errors = set.load_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors.iter().any(|error| {
            error
                .message
                .contains("unsupported package runtime `python`")
                && error.message.contains("only `lua`")
        }),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|error| {
            error
                .message
                .contains("unsupported package runtime `unknown-runtime`")
                && error.message.contains("only `lua`")
        }),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .all(|error| error.source.contains("manifest.toml")),
        "{errors:?}"
    );
}
