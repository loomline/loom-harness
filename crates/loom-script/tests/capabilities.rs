use loom_layout::WorkspaceLayout;
use std::path::{Path, PathBuf};

use loom_script::{EXTENSION_API_VERSION, ExtensionHost, ExtensionOptions};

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

#[test]
fn extension_api_version_matches_documented_value() {
    assert_eq!(EXTENSION_API_VERSION, 1);
}

#[test]
fn capabilities_and_extension_metadata_cover_loose_packages_and_failures() {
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

    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(workspace, ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let names: Vec<String> = set
        .tools()
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["loose_tool".to_string(), "pkg_tool".to_string()]
    );

    let infos = set.extensions();
    assert_eq!(infos.len(), 5, "{infos:?}");

    let loose = infos.iter().find(|info| info.name == "loose").unwrap();
    assert_eq!(loose.id, "loose");
    assert_eq!(loose.version, "0.0.0");
    assert!(loose.source.ends_with("loose.lua"), "{}", loose.source);
    assert_eq!(loose.api_version.as_deref(), Some("1"));
    assert!(loose.capabilities.contains(&"tool:register".to_string()));
    assert!(loose.capabilities.contains(&"session:write".to_string()));
    assert!(loose.capabilities.contains(&"event:subscribe".to_string()));
    assert!(loose.errors.is_empty(), "{:?}", loose.errors);

    let pkg = infos.iter().find(|info| info.name == "pkg").unwrap();
    assert_eq!(pkg.id, "pkg");
    assert_eq!(pkg.version, "1.2.3");
    assert!(pkg.source.ends_with("main.lua"), "{}", pkg.source);
    assert_eq!(pkg.api_version.as_deref(), Some("1"));
    assert_eq!(pkg.capabilities, vec!["tool:register".to_string()]);
    assert!(pkg.errors.is_empty(), "{:?}", pkg.errors);

    let future = infos.iter().find(|info| info.name == "future").unwrap();
    assert_eq!(future.version, "");
    assert!(
        future.source.ends_with("future/manifest.toml"),
        "{}",
        future.source
    );
    assert_eq!(future.api_version, None);
    assert!(future.capabilities.is_empty());
    assert_eq!(future.errors.len(), 1);
    assert!(
        future.errors[0]
            .message
            .contains("requires extension API >=2, host provides 1"),
        "{:?}",
        future.errors
    );

    let gated = infos.iter().find(|info| info.name == "gated").unwrap();
    assert!(
        gated.source.ends_with("gated/manifest.toml"),
        "{}",
        gated.source
    );
    assert_eq!(gated.errors.len(), 1);
    assert!(
        gated.errors[0]
            .message
            .contains("missing requirement: feature:nope"),
        "{:?}",
        gated.errors
    );

    let bad = infos.iter().find(|info| info.name == "bad").unwrap();
    assert!(bad.source.ends_with("bad/manifest.toml"), "{}", bad.source);
    assert_eq!(bad.errors.len(), 1);
    assert!(
        bad.errors[0]
            .message
            .contains("invalid extension manifest:"),
        "{:?}",
        bad.errors
    );

    let load_errors = set.load_errors();
    assert_eq!(load_errors.len(), 3, "{load_errors:?}");
    for expected in [
        "requires extension API >=2, host provides 1",
        "missing requirement: feature:nope",
        "invalid extension manifest:",
    ] {
        assert!(
            load_errors
                .iter()
                .any(|error| error.message.contains(expected)),
            "missing `{expected}` in {load_errors:?}"
        );
    }
    let snapshot_errors = set.snapshot().errors();
    assert_eq!(snapshot_errors.len(), 3, "{snapshot_errors:?}");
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
            "no_session_write",
            "session:write",
            "loom.append_entry{ namespace = \"n\", data = { ok = true } }\n",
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
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(workspace, ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.tools().is_empty());
    assert!(set.commands().is_empty());
    assert!(set.providers().is_empty());
    assert!(set.hooks().is_empty());
    assert!(set.middlewares().is_empty());
    assert!(set.skills().is_empty());
    assert!(set.templates().is_empty());
    assert!(set.subagents().is_empty());

    let errors = set.load_errors();
    for (dir_name, token, _) in ops {
        let expected = format!("missing capability: {token}");
        assert!(
            errors.iter().any(|error| error.message.contains(&expected)),
            "missing `{expected}` in {errors:?}"
        );
        let info = set
            .extensions()
            .into_iter()
            .find(|info| info.name == dir_name)
            .unwrap_or_else(|| panic!("missing metadata for {dir_name}: {errors:?}"));
        assert!(
            info.errors
                .iter()
                .any(|error| error.message.contains(&expected)),
            "metadata for {dir_name} missing `{expected}`: {:?}",
            info.errors
        );
    }
}
