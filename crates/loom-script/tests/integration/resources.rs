use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, COMMAND_REGISTER, CommandContext, HostServiceRouter, RESOURCE_REGISTER,
    ResourceKind, RuntimeAdapter, SESSION_WRITE, SKILL_REGISTER, SUBAGENT_REGISTER, ServiceCall,
    ServiceError, TEMPLATE_REGISTER,
};
use loom_layout::WorkspaceLayout;
use loom_script::{LuaRuntimeAdapter, SubagentDefinition, discover_lua_specs};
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
struct RecordingRouter {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingRouter {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

#[async_trait]
impl HostServiceRouter for RecordingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        if call.service == "session_log" && call.method == "append_entry" {
            let mut entries = self.entries.lock().unwrap();
            let ns = call
                .params
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("extension")
                .to_string();
            let data = call.params.get("data").cloned().unwrap_or(Value::Null);
            entries.push((ns, data));
            return Ok(json!(format!("entry-{}", entries.len())));
        }
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, _service: &str) -> bool {
        true
    }

    fn service_names(&self) -> Vec<String> {
        vec!["session_log".to_string()]
    }
}

fn resource_caps() -> BTreeSet<String> {
    [
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        SUBAGENT_REGISTER,
        COMMAND_REGISTER,
        SESSION_WRITE,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[tokio::test]
async fn skills_templates_subagents_and_commands_are_exposed_and_executable() {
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
    let caps = resource_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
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

    let router = Arc::new(RecordingRouter::default());
    let adapter = LuaRuntimeAdapter::new();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let contrib = generation.contributions();

    let skills: Vec<_> = contrib
        .resources()
        .filter(|r| r.kind == ResourceKind::Skill)
        .collect();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "review");
    assert_eq!(skills[0].metadata["description"], "Review code");
    assert_eq!(
        skills[0].content.as_deref(),
        Some("Inspect the diff and report risks.")
    );

    let templates: Vec<_> = contrib
        .resources()
        .filter(|r| r.kind == ResourceKind::Prompt)
        .collect();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].name, "summarize");
    assert_eq!(templates[0].metadata["description"], "Summarize $1");
    assert_eq!(
        templates[0].content.as_deref(),
        Some("Summarize $1 in ${2:-one sentence}.")
    );

    let subagents: Vec<_> = contrib.subagents().collect();
    assert_eq!(subagents.len(), 1);
    let worker: SubagentDefinition = serde_json::from_value(subagents[0].clone()).unwrap();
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

    let cmd = contrib.commands().next().unwrap().clone();
    assert_eq!(cmd.spec().name, "hello");
    assert_eq!(
        cmd.spec().description.as_deref(),
        Some("Greets and records")
    );
    let ctx = CommandContext {
        scope: AbiExecutionScope::root("sess-1"),
        cancel: CancellationToken::new(),
    };
    assert_eq!(
        cmd.execute("world", ctx).await.unwrap().output.as_deref(),
        Some("hello world:entry-1")
    );
    assert_eq!(
        router.entries(),
        vec![("commands".to_string(), json!({ "args": "world" }))]
    );
    assert!(generation.take_runtime_errors().is_empty());
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn register_subagent_validates_definition_fields() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "invalid_name.lua",
            "loom.register_subagent{ name = \" padded \" }\n",
            "[a-z0-9-]",
        ),
        (
            "zero_turns.lua",
            "loom.register_subagent{ name = \"zero-turns\", max_turns = 0 }\n",
            "max_turns must be at least 1",
        ),
        (
            "bad_mode.lua",
            "loom.register_subagent{ name = \"bad-mode\", permission_mode = \"yolo\" }\n",
            "unsupported permission_mode",
        ),
        (
            "bad_tools.lua",
            "loom.register_subagent{ name = \"bad-tools\", tools = \"read\" }\n",
            "expected a sequence",
        ),
    ];
    for (file, source, _) in cases {
        write_script(dir.path(), file, source);
    }
    let caps = resource_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    assert_eq!(generation.contributions().subagents().count(), 0);
    let errors = generation.load_errors();
    for (_, _, expected) in cases {
        assert!(
            errors.iter().any(|error| error.message.contains(expected)),
            "missing `{expected}` in {errors:?}"
        );
    }
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn package_manifest_grants_resource_registration_tokens() {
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
    let caps = resource_caps();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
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
    assert_eq!(discovered.specs.len(), 1);
    assert_eq!(discovered.specs[0].manifest.name, "pkg");
    assert_eq!(discovered.specs[0].manifest.version, "0.2.0");
    assert_eq!(
        discovered.specs[0].manifest.requires,
        vec![
            "skill:register".to_string(),
            "template:register".to_string(),
            "command:register".to_string(),
        ]
    );

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let contrib = generation.contributions();
    assert_eq!(
        contrib
            .resources()
            .filter(|r| r.kind == ResourceKind::Skill)
            .count(),
        1
    );
    assert_eq!(
        contrib
            .resources()
            .filter(|r| r.kind == ResourceKind::Prompt)
            .count(),
        1
    );
    assert_eq!(contrib.commands().count(), 1);
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn register_skill_preserves_aligned_metadata_fields_and_virtual_resources() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "aligned_skill.lua",
        r#"
loom.register_skill{
  name = "deploy-service",
  description = "Deploy production service",
  instructions = "Follow deployment checklist.",
  license = "MIT",
  compatibility = "Linux and macOS",
  metadata = { version = "2.1", team = "infra" },
  allowed_tools = { "read", "bash" },
  disable_model_invocation = true,
  disable_slash_command = false,
  virtual_resources = {
    ["references/checklist.md"] = "Step 1: Verify canary.",
  },
}
"#,
    );
    let caps: BTreeSet<String> = [SKILL_REGISTER.to_string()].into_iter().collect();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(discovered.load_errors.is_empty());

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let skill = generation
        .contributions()
        .resources()
        .find(|r| r.kind == ResourceKind::Skill)
        .expect("skill registered");
    assert_eq!(skill.name, "deploy-service");
    assert_eq!(
        skill.content.as_deref(),
        Some("Follow deployment checklist.")
    );
    assert_eq!(skill.metadata["description"], "Deploy production service");
    assert_eq!(skill.metadata["license"], "MIT");
    assert_eq!(skill.metadata["compatibility"], "Linux and macOS");
    assert_eq!(skill.metadata["metadata"]["version"], "2.1");
    assert_eq!(skill.metadata["metadata"]["team"], "infra");
    assert_eq!(skill.metadata["allowed-tools"], json!(["read", "bash"]));
    assert_eq!(skill.metadata["disable-model-invocation"], json!(true));
    assert_eq!(skill.metadata["disable-slash-command"], json!(false));
    assert_eq!(
        skill.metadata["virtual_resources"]["references/checklist.md"],
        "Step 1: Verify canary."
    );
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}

#[tokio::test]
async fn resource_register_and_optional_requires_gate_lua_resource_registration() {
    let dir = tempfile::tempdir().unwrap();
    let pkg_res = dir.path().join(".loom/extensions/pkg_res");
    write_file(
        &pkg_res.join("manifest.toml"),
        r#"name = "pkg_res"
version = "0.1.0"
api_version = 1
entry = "main.lua"
requires = ["resource:register"]
"#,
    );
    write_file(
        &pkg_res.join("main.lua"),
        r#"
loom.register_skill{ name = "via-res", description = "Via resource:register", instructions = "ok" }
loom.register_template{ name = "tpl-res", description = "Tpl", template = "hi $1" }
"#,
    );

    let pkg_opt = dir.path().join(".loom/extensions/pkg_opt");
    write_file(
        &pkg_opt.join("manifest.toml"),
        r#"name = "pkg_opt"
version = "0.1.0"
api_version = 1
entry = "main.lua"
requires = []
optional_requires = ["skill:register"]
"#,
    );
    write_file(
        &pkg_opt.join("main.lua"),
        r#"
loom.register_skill{ name = "opt-skill", description = "Via optional_requires", instructions = "opt" }
"#,
    );

    let pkg_denied = dir.path().join(".loom/extensions/pkg_denied");
    write_file(
        &pkg_denied.join("manifest.toml"),
        r#"name = "pkg_denied"
version = "0.1.0"
api_version = 1
entry = "main.lua"
requires = ["command:register"]
"#,
    );
    write_file(
        &pkg_denied.join("main.lua"),
        r#"
loom.register_skill{ name = "unauthorized", description = "Should fail", instructions = "nope" }
"#,
    );

    let caps: BTreeSet<String> = [RESOURCE_REGISTER, SKILL_REGISTER, COMMAND_REGISTER]
        .into_iter()
        .map(str::to_string)
        .collect();
    let cap_list: Vec<String> = caps.iter().cloned().collect();
    let discovered = discover_lua_specs(
        &WorkspaceLayout::new(dir.path(), ".loom"),
        true,
        None,
        &[],
        &cap_list,
        &BTreeMap::new(),
    );
    assert!(discovered.load_errors.is_empty());

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            discovered.specs.to_vec(),
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();

    // pkg_res and pkg_opt succeed; pkg_denied fails with missing capability.
    assert_eq!(generation.load_errors().len(), 1);
    assert_eq!(generation.load_errors()[0].extension_id, "pkg_denied");
    assert!(
        generation.load_errors()[0]
            .message
            .contains("missing capability"),
        "{:?}",
        generation.load_errors()
    );
    let names: Vec<_> = generation
        .contributions()
        .resources()
        .map(|r| (r.kind.clone(), r.name.clone()))
        .collect();
    assert!(names.contains(&(ResourceKind::Skill, "via-res".to_string())));
    assert!(names.contains(&(ResourceKind::Prompt, "tpl-res".to_string())));
    assert!(names.contains(&(ResourceKind::Skill, "opt-skill".to_string())));
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();

    // When host omits skill:register, pkg_opt's optional_requires is not granted and register_skill fails.
    let reduced_caps: BTreeSet<String> = [COMMAND_REGISTER.to_string()].into_iter().collect();
    let opt_only: Vec<_> = discovered
        .specs
        .into_iter()
        .filter(|s| s.id == "pkg_opt")
        .collect();
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            2,
            opt_only.to_vec(),
            reduced_caps.clone(),
            router,
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    assert_eq!(generation.load_errors()[0].extension_id, "pkg_opt");
    assert!(generation.contributions().resources().next().is_none());
    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
