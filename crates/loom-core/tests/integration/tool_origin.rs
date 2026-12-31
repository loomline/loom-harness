use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use loom_core::{
    Tool, ToolContext, ToolDefinition, ToolGroup, ToolOrigin, ToolResult, ToolScope, Toolkit,
};

struct ScopedTool {
    name: &'static str,
    scope: ToolScope,
}

#[async_trait]
impl Tool for ScopedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "scoped tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct PlainTool(&'static str);

#[async_trait]
impl Tool for PlainTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "plain tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

fn tool(name: &'static str) -> Arc<dyn Tool> {
    Arc::new(PlainTool(name))
}

fn origin_pairs(entries: &[(Arc<dyn Tool>, ToolOrigin)]) -> Vec<(String, ToolOrigin)> {
    entries
        .iter()
        .map(|(tool, origin)| (tool.name().to_string(), origin.clone()))
        .collect()
}

fn assert_roundtrip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_value(value).unwrap();
    let back: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(&back, value, "roundtrip failed for {json}");
}

#[test]
fn tool_scope_defaults_to_all_and_can_override() {
    let plain = PlainTool("plain");
    assert_eq!(plain.scope(), ToolScope::All);
    assert_eq!(ToolScope::default(), ToolScope::All);

    let main = ScopedTool {
        name: "main_only",
        scope: ToolScope::Main,
    };
    assert_eq!(main.scope(), ToolScope::Main);

    // Scope is host policy, never part of the model-visible definition.
    let spec = main.spec();
    assert_eq!(spec.name, "main_only");
    let definition = ToolDefinition::from(&spec);
    let value = serde_json::to_value(&definition).unwrap();
    assert!(
        value.get("scope").is_none(),
        "scope must not be model-visible: {value}"
    );

    assert_eq!(serde_json::to_value(ToolScope::All).unwrap(), json!("all"));
    assert_eq!(
        serde_json::to_value(ToolScope::Main).unwrap(),
        json!("main")
    );
    assert_eq!(
        serde_json::from_value::<ToolScope>(json!("main")).unwrap(),
        ToolScope::Main
    );
    assert!(serde_json::from_value::<ToolScope>(json!("other")).is_err());
}

#[test]
fn tool_origin_display_parse_and_serde_roundtrip() {
    let cases = [
        (ToolOrigin::Builtin, "builtin"),
        (ToolOrigin::Extension("goal".into()), "extension:goal"),
        (ToolOrigin::Package("pkg".into()), "package:pkg"),
        (ToolOrigin::Mcp("server".into()), "mcp:server"),
    ];
    for (origin, text) in &cases {
        assert_eq!(origin.to_string(), *text);
        assert_eq!(ToolOrigin::from_str(text), Ok(origin.clone()));
        let value = serde_json::to_value(origin).unwrap();
        assert_eq!(value, json!(text));
        let back: ToolOrigin = serde_json::from_value(value).unwrap();
        assert_eq!(&back, origin);
        assert_roundtrip(origin);
    }

    assert_eq!(ToolOrigin::extension("goal"), cases[1].0);
    assert_eq!(ToolOrigin::package("pkg"), cases[2].0);
    assert_eq!(ToolOrigin::mcp("server"), cases[3].0);
}

#[test]
fn tool_origin_rejects_unknown_and_empty_ids() {
    for raw in [
        "",
        "builtin:",
        "extension",
        "extension:",
        "package",
        "package:",
        "mcp",
        "mcp:",
        "unknown:x",
        "Extension:goal",
    ] {
        assert!(raw.parse::<ToolOrigin>().is_err(), "must reject {raw:?}");
        assert!(
            serde_json::from_value::<ToolOrigin>(json!(raw)).is_err(),
            "serde must reject {raw:?}"
        );
    }
    assert!(serde_json::from_value::<ToolOrigin>(json!(42)).is_err());
    assert!(serde_json::from_value::<ToolOrigin>(json!({"kind": "builtin"})).is_err());
}

#[test]
fn toolkit_defaults_origins_to_builtin_and_tracks_custom_origins() {
    let toolkit = Toolkit::new(vec![tool("a"), tool("b")], vec![]);
    assert_eq!(toolkit.origin_of("a"), Some(ToolOrigin::Builtin));
    assert_eq!(toolkit.origin_of("missing"), None);
    assert_eq!(
        origin_pairs(&toolkit.all_tools_with_origins()),
        vec![
            ("a".to_string(), ToolOrigin::Builtin),
            ("b".to_string(), ToolOrigin::Builtin),
        ]
    );

    let extension = ToolOrigin::Extension("goal".into());
    let package = ToolOrigin::Package("pkg".into());
    let custom = Toolkit::new_with_origins(
        vec![
            (tool("a"), ToolOrigin::Builtin),
            (tool("goal_tool"), extension.clone()),
            (tool("pkg_tool"), package.clone()),
        ],
        vec![],
    );
    assert_eq!(custom.origin_of("goal_tool"), Some(extension.clone()));
    assert_eq!(custom.origin_of("pkg_tool"), Some(package.clone()));
    assert_eq!(
        origin_pairs(&custom.all_tools_with_origins()),
        vec![
            ("a".to_string(), ToolOrigin::Builtin),
            ("goal_tool".to_string(), extension),
            ("pkg_tool".to_string(), package),
        ]
    );
}

#[test]
fn toolkit_origins_survive_group_activation_and_filtering() {
    let extension = ToolOrigin::Extension("goal".into());
    let mcp = ToolOrigin::Mcp("server".into());
    let toolkit = Toolkit::new_with_origins(
        vec![
            (tool("plain"), ToolOrigin::Builtin),
            (tool("goal_tool"), extension.clone()),
            (tool("mcp_tool"), mcp.clone()),
        ],
        vec![
            ToolGroup::new("goal", "goal tools", ["goal_tool"], false),
            ToolGroup::new("mcp", "mcp tools", ["mcp_tool"], false),
        ],
    );

    assert_eq!(
        origin_pairs(&toolkit.active_tools_with_origins()),
        vec![("plain".to_string(), ToolOrigin::Builtin)]
    );
    assert_eq!(toolkit.origin_of("goal_tool"), Some(extension.clone()));
    toolkit.activate_group("goal").unwrap();
    assert_eq!(
        origin_pairs(&toolkit.active_tools_with_origins()),
        vec![
            ("plain".to_string(), ToolOrigin::Builtin),
            ("goal_tool".to_string(), extension),
        ]
    );
    // Inactive tools still report their origin.
    assert_eq!(toolkit.origin_of("mcp_tool"), Some(mcp));
}

#[test]
fn toolkit_with_tool_preserves_existing_origins_and_stamps_new_as_builtin() {
    let extension = ToolOrigin::Extension("goal".into());
    let toolkit = Toolkit::new_with_origins(
        vec![(tool("existing"), extension.clone())],
        vec![ToolGroup::new("g", "group", ["existing", "added"], false)],
    );
    toolkit.activate_group("g").unwrap();

    let with_added = toolkit.with_tool(tool("added"));
    assert_eq!(with_added.origin_of("existing"), Some(extension.clone()));
    assert_eq!(with_added.origin_of("added"), Some(ToolOrigin::Builtin));
    assert_eq!(
        origin_pairs(&with_added.all_tools_with_origins()),
        vec![
            ("existing".to_string(), extension.clone()),
            ("added".to_string(), ToolOrigin::Builtin),
        ]
    );
    assert_eq!(
        origin_pairs(&with_added.active_tools_with_origins()),
        vec![
            ("existing".to_string(), extension.clone()),
            ("added".to_string(), ToolOrigin::Builtin),
        ]
    );

    let package = ToolOrigin::Package("pkg".into());
    let with_origin = toolkit.with_tool_origin(tool("added"), package.clone());
    assert_eq!(with_origin.origin_of("existing"), Some(extension));
    assert_eq!(with_origin.origin_of("added"), Some(package));
    assert!(with_origin.is_tool_active("added"));
}

#[test]
fn toolkit_replacement_stamps_new_origin_and_preserves_others() {
    let goal = ToolOrigin::Extension("goal".into());
    let pkg = ToolOrigin::Package("pkg".into());
    let toolkit = Toolkit::new_with_origins(
        vec![
            (tool("replace_me"), goal.clone()),
            (tool("keep"), pkg.clone()),
        ],
        vec![],
    );

    let replaced = toolkit.with_replaced_tool(tool("replace_me"));
    assert_eq!(replaced.origin_of("replace_me"), Some(ToolOrigin::Builtin));
    assert_eq!(replaced.origin_of("keep"), Some(pkg.clone()));
    assert_eq!(replaced.all_tools().len(), 2);
    assert_eq!(
        origin_pairs(&replaced.all_tools_with_origins()),
        vec![
            ("replace_me".to_string(), ToolOrigin::Builtin),
            ("keep".to_string(), pkg.clone()),
        ]
    );

    let extension = ToolOrigin::Extension("new".into());
    let replaced_origin = toolkit.with_replaced_tool_origin(tool("replace_me"), extension.clone());
    assert_eq!(
        replaced_origin.origin_of("replace_me"),
        Some(extension.clone())
    );
    assert_eq!(replaced_origin.origin_of("keep"), Some(pkg.clone()));

    let appended = toolkit.with_replaced_tool_origin(tool("fresh"), extension.clone());
    assert_eq!(appended.origin_of("fresh"), Some(extension));
    assert_eq!(appended.origin_of("replace_me"), Some(goal));
    assert_eq!(appended.origin_of("keep"), Some(pkg));
    assert_eq!(appended.all_tools().len(), 3);
}
