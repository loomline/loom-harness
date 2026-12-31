use loom_testing::ScriptedProvider;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
};
use loom_session::EntryKind;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("anthropic".to_string()),
        permission_mode: Some("bypass".to_string()),
        trust_project: true,
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(loom_core::StopReason::ToolUse),
        usage: None,
    })]
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_package(workspace: &Path, name: &str, manifest: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions").join(name);
    write_file(&dir.join("manifest.toml"), manifest);
    write_file(&dir.join("main.lua"), source);
}

fn tool_source(name: &str, output: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{name}",
  description = "Test tool",
  schema = {{ type = "object", properties = {{}} }},
  execute = function(args, ctx)
    return "{output}"
  end,
}}
"#
    )
}

fn result_texts(messages: &[Message]) -> Vec<(bool, String)> {
    let mut results = Vec::new();
    for message in messages {
        if message.role != Role::Tool {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                content, is_error, ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push((*is_error, text));
            }
        }
    }
    results
}

#[tokio::test]
async fn lua_append_entry_persists_custom_session_entry() {
    let (_dir, workspace) = make_workspace();
    write_file(
        &workspace
            .join(".loom")
            .join("extensions")
            .join("entries.lua"),
        r#"
loom.register_tool{
  name = "ext_record",
  description = "Record a custom session entry",
  schema = { type = "object", properties = { note = { type = "string" } } },
  execute = function(args, ctx)
    local id = loom.append_entry{
      namespace = "notes",
      data = { note = args.note, count = 2 },
    }
    return "stored:" .. id
  end,
}
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("call_record", "ext_record", json!({"note": "hello"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("record a note", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.take_extension_errors().is_empty());

    let results = result_texts(&session.project().unwrap());
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "{}", results[0].1);
    assert!(results[0].1.starts_with("stored:"), "{}", results[0].1);

    let loaded = session.load_session().unwrap();
    let entry = loaded
        .entries
        .iter()
        .find(|entry| {
            matches!(
                &entry.kind,
                EntryKind::Custom {
                    namespace: Some(namespace),
                    ..
                } if namespace == "extension:entries:notes"
            )
        })
        .expect("custom entry with extension namespace");
    match &entry.kind {
        EntryKind::Custom { namespace, data } => {
            assert_eq!(namespace.as_deref(), Some("extension:entries:notes"));
            assert_eq!(data, &json!({"note": "hello", "count": 2}));
        }
        other => panic!("unexpected entry kind: {other:?}"),
    }
    assert_eq!(results[0].1, format!("stored:{}", entry.id));
}

#[test]
fn extension_capabilities_satisfy_mode_plan_and_skip_missing_feature() {
    let (_dir, workspace) = make_workspace();
    write_package(
        &workspace,
        "planner",
        "name = \"planner\"\nversion = \"0.1.0\"\nrequires = [\"mode:plan\", \"tool:read\", \"tool:register\", \"feature:scripting\"]\nentry = \"main.lua\"\n",
        &tool_source("plan_tool", "planned"),
    );
    write_package(
        &workspace,
        "gated",
        "name = \"gated\"\nversion = \"0.1.0\"\nrequires = [\"feature:nope\"]\nentry = \"main.lua\"\n",
        &tool_source("nope_tool", "nope"),
    );

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    let tool_names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        tool_names.contains(&"plan_tool".to_string()),
        "{tool_names:?}"
    );
    assert!(
        !tool_names.contains(&"nope_tool".to_string()),
        "package requiring feature:nope must not load: {tool_names:?}"
    );

    let errors = session.take_extension_errors();
    assert!(
        errors
            .iter()
            .any(|line| line.contains("missing requirement: feature:nope")),
        "expected requirement error, got {errors:?}"
    );
}
