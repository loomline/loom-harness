use loom_layout::WorkspaceLayout;
use std::path::Path;

use loom_core::{
    CancellationToken, HookRegistry, ToolAnnotations, ToolContext, ToolDescriptor, ToolExposure,
    ToolGroup, ToolLoadout, ToolOrigin,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};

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

fn hook_registry(set: &ExtensionSet) -> HookRegistry {
    let mut registry = HookRegistry::new();
    for hook in set.hooks() {
        registry.add(hook);
    }
    registry
}

#[allow(clippy::too_many_arguments)]
fn descriptor(
    name: &str,
    namespace: Option<&str>,
    exposure: ToolExposure,
    origin: ToolOrigin,
    groups: &[&str],
    default_active: bool,
    read_only: bool,
    destructive: bool,
) -> ToolDescriptor {
    ToolDescriptor {
        name: name.to_string(),
        description: format!("{name} description"),
        namespace: namespace.map(str::to_string),
        exposure,
        origin,
        groups: groups.iter().map(|group| (*group).to_string()).collect(),
        default_active,
        read_only,
        annotations: ToolAnnotations {
            read_only_hint: read_only,
            destructive_hint: destructive,
            idempotent_hint: false,
            open_world_hint: false,
            file_edit_hint: false,
            shell_command_arg: None,
            path_arg: None,
        },
    }
}

fn fixture_loadout() -> ToolLoadout {
    let descriptors = vec![
        descriptor(
            "read_file",
            Some("fs"),
            ToolExposure::Direct,
            ToolOrigin::Builtin,
            &[],
            true,
            true,
            false,
        ),
        descriptor(
            "deferred_web",
            Some("web"),
            ToolExposure::Deferred,
            ToolOrigin::extension("ext"),
            &[],
            false,
            false,
            false,
        ),
        descriptor(
            "hidden_tool",
            None,
            ToolExposure::Hidden,
            ToolOrigin::extension("ext"),
            &[],
            false,
            false,
            true,
        ),
        descriptor(
            "model_tool",
            None,
            ToolExposure::ModelOnly,
            ToolOrigin::Builtin,
            &[],
            true,
            false,
            false,
        ),
        descriptor(
            "grouped_tool",
            Some("fs"),
            ToolExposure::Direct,
            ToolOrigin::Builtin,
            &["group1"],
            true,
            false,
            false,
        ),
        descriptor(
            "deferred_group",
            Some("ns2"),
            ToolExposure::Deferred,
            ToolOrigin::extension("ext"),
            &["dormant"],
            false,
            false,
            false,
        ),
    ];
    let groups = vec![
        ToolGroup::new("group1", "Group one", ["grouped_tool"], true),
        ToolGroup::new("dormant", "Dormant group", ["deferred_group"], false),
    ];
    ToolLoadout::new(descriptors, groups)
}

#[tokio::test]
async fn loadout_event_exposes_descriptor_groups_and_activation() {
    let (_dir, host) = host_with_script(
        r#"
seen = nil
loom.on("tool_loadout", function(ev)
  seen = {
    type = ev.type,
    descriptors = ev.descriptors,
    active = ev.active,
    user_visible = ev.user_visible,
    ceiling = ev.ceiling,
    groups = ev.groups,
  }
  return nil
end)
loom.register_tool{
  name = "dump",
  execute = function() return seen end,
}
"#,
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    let registry = hook_registry(&set);
    let mut loadout = fixture_loadout();
    registry.tool_loadout(&mut loadout).await.unwrap();

    let dump = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "dump")
        .unwrap();
    let result = dump.execute(json!({}), tool_ctx("dump")).await;
    let text = match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text, got {other:?}"),
    };
    let event: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["type"], json!("tool_loadout"));
    assert_eq!(
        event["active"],
        json!(["read_file", "model_tool", "grouped_tool"])
    );
    assert_eq!(event["user_visible"], json!(["read_file", "grouped_tool"]));
    assert_eq!(
        event["ceiling"],
        json!([
            "deferred_group",
            "deferred_web",
            "grouped_tool",
            "model_tool",
            "read_file"
        ])
    );
    let descriptors = event["descriptors"].as_array().unwrap();
    assert_eq!(descriptors.len(), 6);
    let web = &descriptors[1];
    assert_eq!(web["name"], json!("deferred_web"));
    assert_eq!(web["description"], json!("deferred_web description"));
    assert_eq!(web["namespace"], json!("web"));
    assert_eq!(web["exposure"], json!("deferred"));
    assert_eq!(web["origin"], json!("extension:ext"));
    assert_eq!(web["groups"], json!({}));
    assert_eq!(web["default_active"], json!(false));
    assert_eq!(web["read_only"], json!(false));
    assert_eq!(
        web["annotations"],
        json!({
            "read_only_hint": false,
            "destructive_hint": false,
            "idempotent_hint": false,
            "open_world_hint": false,
            "file_edit_hint": false,
            "shell_command_arg": null,
            "path_arg": null,
        })
    );
    let hidden = &descriptors[2];
    assert!(hidden.get("namespace").is_none());
    assert_eq!(hidden["exposure"], json!("hidden"));
    assert_eq!(hidden["annotations"]["destructive_hint"], json!(true));
    let grouped = &descriptors[4];
    assert_eq!(grouped["groups"], json!(["group1"]));
    assert_eq!(grouped["origin"], json!("builtin"));
    let groups = event["groups"].as_array().unwrap();
    assert_eq!(
        groups[0],
        json!({
            "name": "group1",
            "description": "Group one",
            "tools": ["grouped_tool"],
            "default_active": true,
        })
    );
    assert_eq!(groups[1]["name"], json!("dormant"));
    assert_eq!(groups[1]["default_active"], json!(false));
}

#[tokio::test]
async fn loadout_hook_actions_narrow_and_activate_with_sequential_rebuild() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("tool_loadout", function(ev)
  return { allow_only = { "read_file", "deferred_web", "deferred_group" } }
end)
loom.on("tool_loadout", function(ev)
  local web_active = false
  for _, name in ipairs(ev.active) do
    if name == "deferred_web" then web_active = true end
  end
  if web_active then
    return { disable = { "deferred_web" } }
  end
  return { enable = { "deferred_web" }, activate_namespaces = { "ns2" } }
end)
"#,
    );
    let set = host.current();
    let registry = hook_registry(&set);
    let mut loadout = fixture_loadout();
    registry.tool_loadout(&mut loadout).await.unwrap();
    assert!(loadout.in_ceiling("read_file"));
    assert!(loadout.in_ceiling("deferred_web"));
    assert!(loadout.in_ceiling("deferred_group"));
    assert!(!loadout.in_ceiling("model_tool"));
    assert!(!loadout.in_ceiling("grouped_tool"));
    assert!(!loadout.in_ceiling("hidden_tool"));
    assert!(loadout.is_active("read_file"));
    assert!(loadout.is_active("deferred_web"));
    assert!(loadout.is_active("deferred_group"));
    assert!(!loadout.is_active("model_tool"));
    assert!(!loadout.is_active("hidden_tool"));
}

#[tokio::test]
async fn loadout_actions_cannot_bypass_ceiling_hidden_or_prior_denials() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("tool_loadout", function(ev)
  return {
    enable = { "hidden_tool", "deferred_web", "deferred_group" },
    disable = { "read_file" },
    deny_namespaces = { "web" },
  }
end)
"#,
    );
    let set = host.current();
    let registry = hook_registry(&set);
    let mut loadout = fixture_loadout();
    registry.tool_loadout(&mut loadout).await.unwrap();
    // deny_namespaces runs before enable, so the denial wins.
    assert!(loadout.denied().contains("deferred_web"));
    assert!(!loadout.is_active("deferred_web"));
    assert!(!loadout.is_active("hidden_tool"));
    assert!(!loadout.is_active("read_file"));
    assert!(loadout.is_active("deferred_group"));

    let (_dir2, host2) = host_with_script(
        r#"
loom.on("tool_loadout", function(ev)
  return {
    enable = { "deferred_web", "deferred_group" },
    activate_namespaces = { "web", "ns2" },
  }
end)
"#,
    );
    let set2 = host2.current();
    let registry2 = hook_registry(&set2);
    let mut narrowed = fixture_loadout();
    narrowed.allow_only(["read_file"]);
    registry2.tool_loadout(&mut narrowed).await.unwrap();
    assert!(narrowed.in_ceiling("read_file"));
    assert!(!narrowed.in_ceiling("deferred_web"));
    assert!(!narrowed.in_ceiling("deferred_group"));
    assert!(!narrowed.is_active("deferred_web"));
    assert!(!narrowed.is_active("deferred_group"));
    assert!(narrowed.is_active("read_file"));

    // allow_only cannot widen a previously narrowed ceiling.
    let (_dir3, host3) = host_with_script(
        r#"
loom.on("tool_loadout", function(ev)
  return { allow_only = { "read_file", "deferred_web", "deferred_group" } }
end)
"#,
    );
    let registry3 = hook_registry(&host3.current());
    let mut narrowed2 = fixture_loadout();
    narrowed2.allow_only(["read_file"]);
    registry3.tool_loadout(&mut narrowed2).await.unwrap();
    assert_eq!(
        narrowed2.ceiling().iter().cloned().collect::<Vec<_>>(),
        vec!["read_file".to_string()]
    );
}

#[tokio::test]
async fn loadout_hook_accepts_empty_and_nil_actions() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("tool_loadout", function() return nil end)
loom.on("tool_loadout", function() return false end)
loom.on("tool_loadout", function() return {} end)
loom.on("tool_loadout", function()
  return {
    disable = {},
    enable = {},
    deny_namespaces = {},
    activate_namespaces = {},
  }
end)
"#,
    );
    let registry = hook_registry(&host.current());
    let mut loadout = fixture_loadout();
    registry.tool_loadout(&mut loadout).await.unwrap();
    assert_eq!(
        loadout.active_tools(),
        vec!["read_file", "model_tool", "grouped_tool"]
    );
    assert!(loadout.ceiling().contains("deferred_web"));

    let (_dir2, host2) = host_with_script(
        r#"
loom.on("tool_loadout", function()
  return { allow_only = {} }
end)
"#,
    );
    let registry2 = hook_registry(&host2.current());
    let mut narrowed = fixture_loadout();
    registry2.tool_loadout(&mut narrowed).await.unwrap();
    assert!(narrowed.ceiling().is_empty());
    assert!(narrowed.active_tools().is_empty());
}

#[tokio::test]
async fn malformed_loadout_hook_results_fail_closed() {
    let cases = [
        ("string", r#"return "nope""#, "table"),
        (
            "unknown",
            r#"return { nope = {} }"#,
            "unknown tool_loadout action `nope`",
        ),
        ("scalar", r#"return { enable = "read_file" }"#, "enable"),
        ("item", r#"return { disable = { 1 } }"#, "disable[0]"),
        ("runtime", r#"error("boom")"#, "boom"),
    ];
    for (name, body, needle) in cases {
        let source = format!("loom.on(\"tool_loadout\", function() {body} end)\n");
        let (_dir, host) = host_with_script(&source);
        let set = host.current();
        let registry = hook_registry(&set);
        let mut loadout = fixture_loadout();
        let error = match registry.tool_loadout(&mut loadout).await {
            Ok(()) => panic!("{name}: expected failure"),
            Err(error) => error,
        };
        assert!(
            error.message.contains(needle),
            "{name}: expected `{needle}` in `{}`",
            error.message
        );
        assert!(
            error.message.contains("tool_loadout"),
            "{name}: unexpected error: {}",
            error.message
        );
    }
}
