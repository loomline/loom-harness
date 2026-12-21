use loom_layout::WorkspaceLayout;
use std::collections::BTreeMap;
use std::path::Path;

use loom_core::{
    CancellationToken, ContentBlock, ToolAnnotations, ToolContext, ToolExposure, ToolOrigin,
};
use loom_ext::{AgentKind, BackgroundWorkSummary, ExecutionScope};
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
        other => panic!("expected text block, got {other:?}"),
    }
}

#[test]
fn exposure_namespace_default_active_and_annotations_map_to_tool() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "direct_tool",
  namespace = "demo.v1:a-b_c",
  read_only = true,
  annotations = {
    read_only_hint = true,
    destructive_hint = false,
    idempotent_hint = true,
    open_world_hint = true,
    file_edit_hint = true,
    shell_command_arg = "cmd",
  },
  execute = function() return "ok" end,
}
loom.register_tool{
  name = "deferred_tool",
  exposure = "deferred",
  namespace = "web",
  annotations = { destructive_hint = true },
  execute = function() return "ok" end,
}
loom.register_tool{
  name = "hidden_tool",
  exposure = "hidden",
  execute = function() return "ok" end,
}
loom.register_tool{
  name = "model_tool",
  exposure = "model_only",
  default_active = false,
  annotations = { idempotent_hint = true },
  execute = function() return "ok" end,
}
loom.register_tool{
  name = "forced_deferred",
  exposure = "deferred",
  default_active = true,
  execute = function() return "ok" end,
}
"#,
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let tools = set.tools();
    let tool = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
    };

    let direct = tool("direct_tool");
    assert_eq!(direct.exposure(), ToolExposure::Direct);
    assert_eq!(direct.namespace(), Some("demo.v1:a-b_c"));
    assert!(direct.default_active());
    assert_eq!(
        direct.annotations(),
        ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: true,
            file_edit_hint: true,
            shell_command_arg: Some("cmd".to_string()),
            path_arg: None,
        }
    );

    let deferred = tool("deferred_tool");
    assert_eq!(deferred.exposure(), ToolExposure::Deferred);
    assert_eq!(deferred.namespace(), Some("web"));
    assert!(!deferred.default_active());
    assert_eq!(
        deferred.annotations(),
        ToolAnnotations {
            destructive_hint: true,
            ..ToolAnnotations::default()
        }
    );

    let hidden = tool("hidden_tool");
    assert_eq!(hidden.exposure(), ToolExposure::Hidden);
    assert_eq!(hidden.namespace(), None);
    assert!(!hidden.default_active());

    let model_tool = tool("model_tool");
    assert_eq!(model_tool.exposure(), ToolExposure::ModelOnly);
    assert!(!model_tool.default_active());
    assert!(model_tool.annotations().idempotent_hint);
    assert!(!model_tool.annotations().read_only_hint);

    assert!(tool("forced_deferred").default_active());
}

#[test]
fn malformed_exposure_namespace_and_annotations_fail_registration() {
    let cases = [
        ("bad_exposure.lua", "exposure = \"sometimes\",", "exposure"),
        ("bad_exposure_type.lua", "exposure = 1,", "exposure"),
        ("empty_namespace.lua", "namespace = \"\",", "namespace"),
        (
            "long_namespace.lua",
            &format!("namespace = \"{}\",", "a".repeat(65)),
            "namespace",
        ),
        (
            "bad_namespace_char.lua",
            "namespace = \"bad space\",",
            "namespace",
        ),
        ("bad_namespace_type.lua", "namespace = true,", "namespace"),
        (
            "bad_default_active.lua",
            "default_active = \"yes\",",
            "default_active",
        ),
        (
            "bad_annotations_type.lua",
            "annotations = true,",
            "annotations",
        ),
        (
            "bad_annotations_flag.lua",
            "annotations = { read_only_hint = \"yes\" },",
            "annotations.read_only_hint",
        ),
        (
            "bad_annotations_destructive.lua",
            "annotations = { destructive_hint = 1 },",
            "annotations.destructive_hint",
        ),
        (
            "bad_annotations_file_edit.lua",
            "annotations = { file_edit_hint = \"yes\" },",
            "annotations.file_edit_hint",
        ),
        (
            "bad_annotations_shell_arg.lua",
            "annotations = { shell_command_arg = 1 },",
            "annotations.shell_command_arg",
        ),
        (
            "bad_annotations_shell_arg_empty.lua",
            "annotations = { shell_command_arg = \"\" },",
            "annotations.shell_command_arg",
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (file, options, _field) in cases {
        let name = file.trim_end_matches(".lua");
        let source = format!(
            "loom.register_tool{{ name = \"{name}\", {options} execute = function() return \"ok\" end }}\n"
        );
        write_script(dir.path(), file, &source);
    }
    write_script(
        dir.path(),
        "good.lua",
        "loom.register_tool{ name = \"good\", namespace = \"ok_ns\", execute = function() return \"ok\" end }\n",
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    let names: Vec<String> = set
        .tools()
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert_eq!(names, vec!["good".to_string()]);
    let errors = set.load_errors();
    assert_eq!(errors.len(), cases.len(), "{errors:?}");
    for (file, _options, field) in cases {
        let error = errors
            .iter()
            .find(|error| error.source.ends_with(file))
            .unwrap_or_else(|| panic!("missing load error for {file}: {errors:?}"));
        assert!(
            error.message.contains(field),
            "error for {file} should mention {field}: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn tools_with_origins_tracks_extension_sources_and_scoped_views() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "alpha.lua",
        r#"
loom.register_tool{
  name = "shared",
  description = "alpha",
  exposure = "direct",
  execute = function() return "alpha" end,
}
loom.register_tool{
  name = "only_alpha",
  execute = function() return "alpha-only" end,
}
"#,
    );
    write_script(
        dir.path(),
        "beta.lua",
        r#"
loom.register_tool{
  name = "shared",
  description = "beta",
  exposure = "deferred",
  namespace = "beta_ns",
  execute = function() return "beta" end,
}
loom.register_tool{
  name = "only_beta",
  execute = function() return "beta-only" end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let listed: Vec<(String, ToolOrigin)> = set
        .tools_with_origins()
        .into_iter()
        .map(|(tool, origin)| (tool.name().to_string(), origin))
        .collect();
    assert_eq!(
        listed,
        vec![
            (
                "only_alpha".to_string(),
                ToolOrigin::Extension("alpha".to_string())
            ),
            (
                "shared".to_string(),
                ToolOrigin::Extension("beta".to_string())
            ),
            (
                "only_beta".to_string(),
                ToolOrigin::Extension("beta".to_string())
            ),
        ]
    );
    let shared = set
        .tools_with_origins()
        .into_iter()
        .find(|(tool, _)| tool.name() == "shared")
        .map(|(tool, _)| tool)
        .unwrap();
    assert_eq!(shared.description(), "beta");
    assert_eq!(shared.exposure(), ToolExposure::Deferred);
    assert_eq!(shared.namespace(), Some("beta_ns"));
    assert!(!shared.default_active());

    let scope = ExecutionScope {
        session_id: "sess-1".to_string(),
        agent_id: "agent-1".to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: None,
        trigger: None,
        background_work: BackgroundWorkSummary {
            active: 0,
            queued: 0,
        },
        host: BTreeMap::new(),
    };
    let scoped = set.scoped(scope);
    let scoped_listed: Vec<(String, ToolOrigin)> = scoped
        .tools_with_origins()
        .into_iter()
        .map(|(tool, origin)| (tool.name().to_string(), origin))
        .collect();
    assert_eq!(scoped_listed, listed);
    let scoped_shared = scoped
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "shared")
        .unwrap();
    assert_eq!(scoped_shared.namespace(), Some("beta_ns"));
    let result = scoped_shared
        .execute(serde_json::json!({}), tool_ctx("shared"))
        .await;
    assert_eq!(text_of(&result), "beta");
    let alpha_only = scoped
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "only_alpha")
        .unwrap();
    assert_eq!(
        text_of(
            &alpha_only
                .execute(serde_json::json!({}), tool_ctx("only_alpha"))
                .await
        ),
        "alpha-only"
    );
}
