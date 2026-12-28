mod app_server_support;

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use app_server_support::{create_session, spawn_server, test_config};
use loom_coding_agent::commands::INIT_PROMPT;
use loom_coding_agent::config::Config;
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        Self {
            _lock: lock,
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes environment access
            // through `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn isolated_env() -> (tempfile::TempDir, EnvGuard) {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join(".loom");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut env = EnvGuard::new();
    env.set("HOME", dir.path());
    env.set("LOOM_CONFIG_DIR", &config_dir);
    (dir, env)
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".loom")).unwrap();
    (dir, ws)
}

fn project_config() -> Config {
    let mut config = test_config();
    config.trust_project = true;
    config
}

fn write_fixtures(workspace: &Path) {
    let skill_dir = workspace.join(".loom/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nInspect the diff carefully.\n",
    )
    .unwrap();
    let prompt_dir = workspace.join(".loom/prompts");
    std::fs::create_dir_all(&prompt_dir).unwrap();
    std::fs::write(
        prompt_dir.join("summarize.md"),
        "---\ndescription: Summarize a topic\n---\nSummarize $1 in ${2:-one line}.\n",
    )
    .unwrap();
    #[cfg(feature = "scripting")]
    {
        let extension_dir = workspace.join(".loom/extensions");
        std::fs::create_dir_all(&extension_dir).unwrap();
        std::fs::write(
            extension_dir.join("hello.lua"),
            r#"
loom.register_command{
  name = "hello",
  description = "Greet someone",
  execute = function(args, ctx) return "hi " .. args end,
}
"#,
        )
        .unwrap();
    }
}

#[tokio::test]
async fn command_methods_match_repl_resolution_over_app_server() {
    let (_env_dir, _env) = isolated_env();
    let (_dir, ws) = workspace();
    write_fixtures(&ws);
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut client, _handle) = spawn_server(&ws, project_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let listed = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    let commands = listed["commands"].as_array().expect("commands array");
    let entry = |name: &str| {
        commands
            .iter()
            .find(|command| command["name"] == name)
            .unwrap_or_else(|| panic!("missing command {name}: {commands:?}"))
    };
    let skill = entry("skill:review");
    assert_eq!(skill["kind"], "skill");
    assert_eq!(skill["description"], "Review changes");
    assert_eq!(skill["output_action"], "submit_to_model");
    assert_eq!(skill["aliases"], json!(["review"]));
    let template = entry("summarize");
    assert_eq!(template["kind"], "template");
    assert_eq!(template["description"], "Summarize a topic");
    assert_eq!(template["output_action"], "submit_to_model");
    let mcp = entry("mcp");
    assert_eq!(mcp["kind"], "extension");
    assert_eq!(mcp["source"], "builtin");
    assert_eq!(mcp["output_action"], "display");

    let init = entry("init");
    assert_eq!(init["kind"], "template");
    assert_eq!(init["source"], "builtin");
    assert_eq!(init["output_action"], "submit_to_model");
    assert_eq!(init["overrides_local"], true);
    assert!(init["argument_hint"].is_null());
    assert!(
        init["description"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    let mode = entry("mode");
    assert_eq!(mode["kind"], "extension");
    assert_eq!(mode["source"], "builtin");
    assert_eq!(mode["argument_hint"], "[name]");
    assert_eq!(mode["action"]["kind"], "pick_permission_mode");
    let extensions = entry("extensions");
    assert_eq!(extensions["action"]["kind"], "list_extensions");
    let reload_ext = entry("reload-extensions");
    assert_eq!(reload_ext["action"]["kind"], "reload_extensions");
    let reload_res = entry("reload-resources");
    assert_eq!(reload_res["action"]["kind"], "reload_resources");
    let cont = entry("continue");
    assert_eq!(cont["action"]["kind"], "continue_session");
    let plan = entry("plan");
    assert_eq!(plan["kind"], "extension");
    assert_eq!(plan["argument_hint"], "[status|on|off|view]");
    let ext = entry("ext");
    assert_eq!(ext["kind"], "extension");
    assert_eq!(ext["source"], "builtin");
    assert_eq!(
        ext["argument_hint"],
        "list|search|install|remove|update ..."
    );

    let init_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "init", "arguments": ""}),
        )
        .await;
    assert_eq!(init_result["output"], INIT_PROMPT);
    assert!(INIT_PROMPT.contains("AGENTS.md"), "{INIT_PROMPT}");

    let mode_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mode", "arguments": ""}),
        )
        .await;
    assert!(
        mode_result["output"]
            .as_str()
            .is_some_and(|s| s.starts_with("permission mode: bypass\n")),
        "{mode_result}"
    );
    let mode_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mode", "arguments": "accept-edits"}),
        )
        .await;
    assert!(
        mode_result["output"]
            .as_str()
            .is_some_and(|s| s.starts_with("permission mode set to accept-edits\n")),
        "{mode_result}"
    );
    let mode_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mode", "arguments": "  "}),
        )
        .await;
    assert!(
        mode_result["output"]
            .as_str()
            .is_some_and(|s| s.starts_with("permission mode: accept-edits\n")),
        "{mode_result}"
    );
    let invalid_mode = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "mode", "arguments": "bogus"}),
        )
        .await;
    assert_eq!(invalid_mode["code"], -32602);
    assert_eq!(invalid_mode["data"]["kind"], "invalid_request");
    assert!(
        invalid_mode["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown permission mode: bogus")),
        "{invalid_mode}"
    );

    let plan_path = loom_coding_agent::config::workspace_layout(&ws)
        .state_dir()
        .join("plans")
        .join(format!("{session_id}.md"));
    let plan_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "plan", "arguments": ""}),
        )
        .await;
    assert_eq!(
        plan_result["output"],
        format!("plan mode: inactive\nno plan yet ({})", plan_path.display())
    );
    let plan_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "plan", "arguments": "on"}),
        )
        .await;
    assert_eq!(plan_result["output"], "plan mode enabled");
    let mode_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mode", "arguments": ""}),
        )
        .await;
    assert!(
        mode_result["output"]
            .as_str()
            .is_some_and(|s| s.starts_with("permission mode: accept-edits (plan mode active)\n")),
        "{mode_result}"
    );
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    std::fs::write(&plan_path, "# Plan\n- step\n").unwrap();
    let plan_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "plan", "arguments": ""}),
        )
        .await;
    assert_eq!(
        plan_result["output"],
        format!(
            "plan mode: active\nplan ({}):\n# Plan\n- step\n",
            plan_path.display()
        )
    );
    let plan_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "plan", "arguments": "OFF"}),
        )
        .await;
    assert_eq!(plan_result["output"], "plan mode disabled");
    let invalid_plan = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "plan", "arguments": "sideways"}),
        )
        .await;
    assert_eq!(invalid_plan["code"], -32602);
    assert_eq!(invalid_plan["message"], "usage: /plan [status|on|off|view]");

    let ext_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ext", "arguments": ""}),
        )
        .await;
    let ext_output = ext_result["output"].as_str().expect("ext output");
    assert!(ext_output.contains("generation:"), "{ext_output}");
    assert!(ext_output.contains("/ext install"), "{ext_output}");
    assert!(ext_output.contains("loom ext"), "{ext_output}");
    let ext_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ext", "arguments": "reload"}),
        )
        .await;
    assert!(
        matches!(
            ext_result["output"].as_str(),
            Some("extensions unchanged" | "extensions reloaded")
        ),
        "{ext_result}"
    );
    let ext_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "ext", "arguments": "list --project"}),
        )
        .await;
    assert_eq!(ext_result["output"], "no packages installed");
    let invalid_ext = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ext", "arguments": "bogus"}),
        )
        .await;
    assert_eq!(invalid_ext["code"], -32602);
    assert!(
        invalid_ext["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown /ext command `bogus`")),
        "{invalid_ext}"
    );

    // Built-in command registered in the builtins snapshot runs normally
    // through command/run and reports MCP status.
    let mcp_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "mcp", "arguments": ""}),
        )
        .await;
    let mcp_output = mcp_result["output"].as_str().expect("mcp output");
    assert!(
        mcp_output.contains("no MCP servers configured"),
        "{mcp_output}"
    );
    assert!(mcp_output.contains("mcp.json"), "{mcp_output}");

    let skill_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "review", "arguments": "src/lib.rs"}),
        )
        .await;
    assert_eq!(skill_result["output_action"], "submit_to_model");
    assert_eq!(skill_result["command"]["name"], "skill:review");
    assert_eq!(skill_result["command"]["aliases"], json!(["review"]));
    let skill_output = skill_result["output"].as_str().expect("skill output");
    assert!(skill_output.contains("Skill directory:"), "{skill_output}");
    assert!(
        skill_output.contains(".loom/skills/review"),
        "{skill_output}"
    );
    assert!(
        skill_output.contains("Inspect the diff carefully."),
        "{skill_output}"
    );
    assert!(skill_output.contains("src/lib.rs"), "{skill_output}");

    let prefixed_skill = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "skill:review", "arguments": "src/main.rs"}),
        )
        .await;
    let prefixed_output = prefixed_skill["output"].as_str().expect("skill output");
    assert!(
        prefixed_output.contains("Inspect the diff carefully.")
            && prefixed_output.contains("src/main.rs"),
        "{prefixed_output}"
    );

    let template_result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "summarize", "arguments": "rust"}),
        )
        .await;
    assert_eq!(template_result["output"], "Summarize rust in one line.");

    let unknown = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "missing", "arguments": ""}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);
    assert_eq!(unknown["data"]["kind"], "not_found");
    assert_eq!(unknown["message"], "unknown command: missing");

    #[cfg(feature = "scripting")]
    {
        let extension = entry("hello");
        assert_eq!(extension["kind"], "extension");
        assert_ne!(extension["source"], "builtin");
        let extension_result = client
            .call(
                "command/run",
                json!({"session_id": session_id, "name": "hello", "arguments": "bob"}),
            )
            .await;
        assert_eq!(extension_result["output"], "hi bob");
    }
}

#[tokio::test]
async fn disabled_coding_commands_are_hidden_and_rejected_over_app_server() {
    let (_env_dir, _env) = isolated_env();
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.builtins.disabled = vec![
        "command:init".to_string(),
        "command:mode".to_string(),
        "command:plan".to_string(),
        "command:ext".to_string(),
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (mut client, _handle) = spawn_server(&ws, config, Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let listed = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    let commands = listed["commands"].as_array().expect("commands array");
    for name in ["init", "mode", "plan", "ext"] {
        assert!(
            !commands.iter().any(|command| command["name"] == name),
            "disabled command {name} still listed: {commands:?}"
        );
        let error = client
            .call_err(
                "command/run",
                json!({"session_id": session_id, "name": name, "arguments": ""}),
            )
            .await;
        assert_eq!(error["code"], -32002, "{error}");
        assert_eq!(error["data"]["kind"], "not_found", "{error}");
        assert_eq!(error["message"], format!("unknown command: {name}"));
    }
}
