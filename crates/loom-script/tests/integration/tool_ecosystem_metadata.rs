use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, ToolAnnotations, ToolContext, ToolExposure};
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, AgentKind, BackgroundWorkSummary, ExtensionOrigin,
    HostServiceRouter, RuntimeAdapter, ServiceCall, ServiceError, TOOL_REGISTER,
};
use loom_layout::WorkspaceLayout;
use loom_script::{LuaRuntimeAdapter, discover_lua_specs};
use serde_json::{Value, json};

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

async fn load_workspace(dir: &Path) -> Box<dyn AdapterGeneration> {
    let caps: BTreeSet<String> = [TOOL_REGISTER].into_iter().map(str::to_string).collect();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir, ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(
        discovered.load_errors.is_empty(),
        "{:?}",
        discovered.load_errors
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap()
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

#[tokio::test]
async fn exposure_namespace_default_active_and_annotations_map_to_tool() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "ext.lua",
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
    let generation = load_workspace(dir.path()).await;
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let tools: Vec<_> = generation.contributions().tools().collect();
    let tool = |name: &str| {
        tools
            .iter()
            .find(|contrib| contrib.tool.name() == name)
            .map(|contrib| &contrib.tool)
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
            workdir_arg: None,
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
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn malformed_exposure_namespace_and_annotations_fail_registration() {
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
    let generation = load_workspace(dir.path()).await;
    let names: Vec<String> = generation
        .contributions()
        .tools()
        .map(|contrib| contrib.tool.name().to_string())
        .collect();
    assert_eq!(names, vec!["good".to_string()]);
    let errors = generation.load_errors();
    assert_eq!(errors.len(), cases.len(), "{errors:?}");
    for (file, _options, field) in cases {
        let ext_id = file.trim_end_matches(".lua");
        let error = errors
            .iter()
            .find(|error| error.extension_id == ext_id)
            .unwrap_or_else(|| panic!("missing load error for {ext_id}: {errors:?}"));
        assert!(
            error.message.contains(field),
            "error for {file} should mention {field}: {}",
            error.message
        );
    }
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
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
    let generation = load_workspace(dir.path()).await;
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let listed: Vec<(String, ExtensionOrigin)> = generation
        .contributions()
        .tools()
        .map(|contrib| (contrib.tool.name().to_string(), contrib.origin.clone()))
        .collect();
    assert_eq!(
        listed,
        vec![
            ("shared".to_string(), ExtensionOrigin::extension("alpha"),),
            (
                "only_alpha".to_string(),
                ExtensionOrigin::extension("alpha"),
            ),
            ("shared".to_string(), ExtensionOrigin::extension("beta"),),
            ("only_beta".to_string(), ExtensionOrigin::extension("beta"),),
        ]
    );

    let scope = AbiExecutionScope {
        session_id: "sess-1".to_string(),
        agent_id: Some("agent-1".to_string()),
        parent_session_id: None,
        agent_kind: AgentKind::Root,
        model: None,
        trigger: None,
        workspace: Some(dir.path().to_path_buf()),
        background_work: BackgroundWorkSummary {
            active: 0,
            queued: 0,
        },
        host_metadata: BTreeMap::new(),
    };
    let scoped =
        generation.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(scope));
    let scoped_listed: Vec<(String, ExtensionOrigin)> = scoped
        .tools()
        .map(|contrib| (contrib.tool.name().to_string(), contrib.origin.clone()))
        .collect();
    assert_eq!(scoped_listed, listed);

    let beta_shared = scoped
        .tools()
        .find(|contrib| {
            contrib.tool.name() == "shared" && contrib.origin == ExtensionOrigin::extension("beta")
        })
        .unwrap();
    assert_eq!(beta_shared.tool.description(), "beta");
    assert_eq!(beta_shared.tool.exposure(), ToolExposure::Deferred);
    assert_eq!(beta_shared.tool.namespace(), Some("beta_ns"));
    assert!(!beta_shared.tool.default_active());
    let result = beta_shared
        .tool
        .execute(json!({}), tool_ctx("shared"))
        .await;
    assert_eq!(text_of(&result), "beta");

    let alpha_only = scoped
        .tools()
        .find(|contrib| contrib.tool.name() == "only_alpha")
        .unwrap();
    assert_eq!(
        text_of(
            &alpha_only
                .tool
                .execute(json!({}), tool_ctx("only_alpha"))
                .await
        ),
        "alpha-only"
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
