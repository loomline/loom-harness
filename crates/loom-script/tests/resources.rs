use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_script::{
    EntrySink, ExtensionHost, ExtensionOptions, RegisteredSkill, RegisteredTemplate,
};
use serde_json::{Value, json};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn write_script(workspace: &Path, name: &str, source: &str) {
    write_file(
        &workspace.join(".loom").join("extensions").join(name),
        source,
    );
}

#[derive(Default)]
struct RecordingSink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl EntrySink for RecordingSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

#[tokio::test]
async fn skills_templates_and_commands_are_exposed_and_executable() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "resources.lua",
        r#"
loom.register_skill{
  name = "review",
  description = "Review code",
  instructions = "Inspect the diff and report risks.",
}
loom.register_template{
  name = "summarize",
  description = "Summarize $1",
  template = "Summarize $1 in ${2:-one sentence}.",
}
loom.register_subagent{
  name = "worker",
  description = "Background worker",
  prompt = "Do the task carefully.",
  model = "test-model",
  tools = { "read", "bash" },
  disallowed_tools = { "delegate" },
  permission_mode = "accept-edits",
  max_turns = 4,
  timeout_ms = 5000,
}
loom.register_command{
  name = "hello",
  description = "Greets and records",
  execute = function(args, ctx)
    local id = ctx.append_entry{ namespace = "commands", data = { args = args } }
    return "hello " .. args .. ":" .. id
  end,
}
"#,
    );
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(
        set.skills(),
        vec![RegisteredSkill::new(
            "review",
            "Review code",
            "Inspect the diff and report risks.",
        )]
    );
    assert_eq!(
        set.templates(),
        vec![RegisteredTemplate::new(
            "summarize",
            "Summarize $1",
            "Summarize $1 in ${2:-one sentence}.",
        )]
    );
    let subagents = set.subagents();
    assert_eq!(subagents.len(), 1);
    let worker = &subagents[0];
    assert_eq!(worker.name, "worker");
    assert_eq!(worker.description, "Background worker");
    assert_eq!(worker.prompt.as_deref(), Some("Do the task carefully."));
    assert_eq!(worker.model.as_deref(), Some("test-model"));
    assert_eq!(
        worker.tools,
        Some(vec!["read".to_string(), "bash".to_string()])
    );
    assert_eq!(worker.disallowed_tools, vec!["delegate".to_string()]);
    assert_eq!(
        worker.permission_mode.as_ref().map(|mode| mode.as_str()),
        Some("accept-edits")
    );
    assert_eq!(worker.max_turns, Some(4));
    assert_eq!(worker.timeout_ms, Some(5000));
    let commands = set.commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "hello");
    assert_eq!(commands[0].description, "Greets and records");

    assert_eq!(
        set.run_command("hello", "world").await.unwrap(),
        Some("hello world:entry-1".to_string())
    );
    assert_eq!(set.run_command("missing", "").await.unwrap(), None);
    assert_eq!(
        sink.entries(),
        vec![("commands".to_string(), json!({"args": "world"}))]
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn skills_and_templates_override_by_name_across_extensions() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "a_first.lua",
        r#"
loom.register_skill{ name = "shared", description = "first", instructions = "one" }
loom.register_template{ name = "shared", description = "first", template = "one" }
loom.register_subagent{ name = "shared", description = "first", max_turns = 1 }
"#,
    );
    write_script(
        dir.path(),
        "b_second.lua",
        r#"
loom.register_skill{ name = "shared", description = "second", instructions = "two" }
loom.register_template{ name = "shared", description = "second", template = "two" }
loom.register_subagent{ name = "shared", description = "second", max_turns = 2 }
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert_eq!(
        set.skills(),
        vec![RegisteredSkill::new("shared", "second", "two")]
    );
    assert_eq!(
        set.templates(),
        vec![RegisteredTemplate::new("shared", "second", "two")]
    );
    let subagents = set.subagents();
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0].name, "shared");
    assert_eq!(subagents[0].description, "second");
    assert_eq!(subagents[0].max_turns, Some(2));
}

#[test]
fn register_subagent_validates_definition_fields() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "invalid_name.lua",
            "loom.register_subagent{ name = \" padded \" }\n",
            "leading or trailing whitespace",
        ),
        (
            "zero_turns.lua",
            "loom.register_subagent{ name = \"zero_turns\", max_turns = 0 }\n",
            "max_turns must be at least 1",
        ),
        (
            "bad_mode.lua",
            "loom.register_subagent{ name = \"bad_mode\", permission_mode = \"yolo\" }\n",
            "unsupported permission_mode",
        ),
        (
            "bad_tools.lua",
            "loom.register_subagent{ name = \"bad_tools\", tools = \"read\" }\n",
            "`tools` must be a table",
        ),
    ];
    for (file, source, _) in cases {
        write_script(dir.path(), file, source);
    }
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.subagents().is_empty());
    let errors = set.load_errors();
    for (_, _, expected) in cases {
        assert!(
            errors.iter().any(|error| error.message.contains(expected)),
            "missing `{expected}` in {errors:?}"
        );
    }
}

#[test]
fn package_manifest_grants_resource_registration_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".loom").join("extensions").join("pkg");
    write_file(
        &root.join("manifest.toml"),
        r#"name = "pkg"
version = "0.2.0"
api_version = ">=1,<2"
entry = "main.lua"
requires = ["skill:register", "template:register", "command:register"]
"#,
    );
    write_file(
        &root.join("main.lua"),
        r#"
loom.register_skill{ name = "pkg_skill", instructions = "pkg" }
loom.register_template{ name = "pkg_template", template = "pkg $1" }
loom.register_command{ name = "pkg_cmd", execute = function() return "pkg" end }
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(set.skills().len(), 1);
    assert_eq!(set.templates().len(), 1);
    assert_eq!(set.commands().len(), 1);
    let info = &set.extensions()[0];
    assert_eq!(info.name, "pkg");
    assert_eq!(info.version, "0.2.0");
    assert_eq!(
        info.capabilities,
        vec![
            "skill:register".to_string(),
            "template:register".to_string(),
            "command:register".to_string(),
        ]
    );
    assert!(info.errors.is_empty(), "{:?}", info.errors);
}
