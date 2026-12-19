use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::time::Duration;

use loom_core::{ExecutionMode, ToolScope};
use loom_script::{ExtensionHost, ExtensionOptions};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_script(source: &str) -> (tempfile::TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    (dir, host)
}

#[test]
fn tool_metadata_options_map_to_tool_trait_methods() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "seq_tool",
  description = "Sequential mutating tool",
  parameters = { type = "object", properties = {} },
  execution_mode = "sequential",
  timeout_ms = 1500,
  read_only = true,
  scope = "main",
  execute = function() return "ok" end,
}
loom.register_tool{
  name = "default_tool",
  execute = function() return "ok" end,
}
"#,
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    let seq = tools
        .iter()
        .find(|tool| tool.name() == "seq_tool")
        .expect("seq_tool registered");
    assert_eq!(seq.description(), "Sequential mutating tool");
    assert_eq!(seq.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(seq.timeout(), Some(Duration::from_millis(1500)));
    assert!(seq.is_read_only());
    assert_eq!(seq.scope(), ToolScope::Main);

    let default = tools
        .iter()
        .find(|tool| tool.name() == "default_tool")
        .expect("default_tool registered");
    assert_eq!(default.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(default.timeout(), None);
    assert!(!default.is_read_only());
    assert_eq!(default.scope(), ToolScope::All);
}

#[test]
fn malformed_tool_metadata_fails_registration() {
    let cases = [
        (
            "bad_mode.lua",
            "bad_mode",
            "execution_mode = \"turbo\",",
            "execution_mode",
        ),
        (
            "bad_mode_type.lua",
            "bad_mode_type",
            "execution_mode = 1,",
            "execution_mode",
        ),
        (
            "bad_timeout_zero.lua",
            "bad_timeout_zero",
            "timeout_ms = 0,",
            "timeout_ms",
        ),
        (
            "bad_timeout_neg.lua",
            "bad_timeout_neg",
            "timeout_ms = -5,",
            "timeout_ms",
        ),
        (
            "bad_timeout_type.lua",
            "bad_timeout_type",
            "timeout_ms = \"10\",",
            "timeout_ms",
        ),
        (
            "bad_read_only.lua",
            "bad_read_only",
            "read_only = \"yes\",",
            "read_only",
        ),
        (
            "bad_scope.lua",
            "bad_scope",
            "scope = \"children\",",
            "scope",
        ),
        (
            "bad_scope_type.lua",
            "bad_scope_type",
            "scope = true,",
            "scope",
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (file, name, options, _field) in cases {
        let source = format!(
            "loom.register_tool{{ name = \"{name}\", {options} execute = function() return \"ok\" end }}\n"
        );
        write_script(dir.path(), file, &source);
    }
    write_script(
        dir.path(),
        "good.lua",
        "loom.register_tool{ name = \"good\", execute = function() return \"ok\" end }\n",
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let names: Vec<String> = set
        .tools()
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, vec!["good".to_string()]);
    let errors = set.load_errors();
    assert_eq!(errors.len(), cases.len(), "{errors:?}");
    for (file, name, _options, field) in cases {
        let error = errors
            .iter()
            .find(|error| error.source.ends_with(file))
            .unwrap_or_else(|| panic!("missing load error for {name}: {errors:?}"));
        assert!(
            error.message.contains(field),
            "error for {file} should mention {field}: {}",
            error.message
        );
    }
}
