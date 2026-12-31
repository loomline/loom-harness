mod subagent_support;

#[cfg(feature = "scripting")]
use std::sync::Arc;

use loom_coding_agent::config::Config;
#[cfg(feature = "scripting")]
use loom_coding_agent::config::SubagentDefinitionConfig;
#[cfg(feature = "scripting")]
use loom_coding_agent::session::CodingSession;
#[cfg(feature = "scripting")]
use loom_core::AgentEndReason;
use loom_core::{ErrorKind, PermissionMode};
#[cfg(feature = "scripting")]
use loom_testing::ScriptedProvider;
#[cfg(feature = "scripting")]
use serde_json::json;
use tempfile::tempdir;

#[cfg(feature = "scripting")]
use subagent_support::{assistant_calls, assistant_text, run, test_config, workspace};

#[test]
fn project_subagent_definitions_require_trust() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    let user_body = r#"
model = "test-model"
provider = "openai"

[models."test-model"]
provider = "openai"

[subagents.user-worker]
description = "user worker"
"#;
    let project_body = r#"
[subagents.project-only]
description = "project worker"
permission_mode = "dont-ask"

[subagents.user-worker]
description = "project override"
"#;
    std::fs::write(&user_path, user_body).unwrap();
    std::fs::write(&project_path, project_body).unwrap();

    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(!untrusted.trust_project);
    assert!(!untrusted.subagents.contains_key("project-only"));
    assert_eq!(
        untrusted.subagents["user-worker"].description,
        "user worker"
    );

    std::fs::write(&user_path, format!("trust_project = true\n{user_body}")).unwrap();
    let trusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(trusted.trust_project);
    assert_eq!(
        trusted.subagents["project-only"].permission_mode,
        Some(PermissionMode::new("dont-ask"))
    );
    assert_eq!(
        trusted.subagents["user-worker"].description,
        "project override"
    );

    let invalid_project = "[subagents.project-only]\npermission_mode = \"nope\"\n";
    std::fs::write(&project_path, invalid_project).unwrap();
    std::fs::write(&user_path, user_body).unwrap();
    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(!untrusted.subagents.contains_key("project-only"));
    std::fs::write(&user_path, format!("trust_project = true\n{user_body}")).unwrap();
    let error = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("unsupported permission_mode `nope`"),
        "{error}"
    );
}

#[test]
fn project_subagent_settings_require_trust() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    let user_body = r#"
model = "test-model"
provider = "openai"

[models."test-model"]
provider = "openai"

[subagent]
max_depth = 2
timeout_ms = 500
"#;
    let project_body = r#"
[subagent]
max_concurrent = 9
timeout_ms = 25

[subagent.budget]
enabled = true
limit_tokens = 400
"#;
    std::fs::write(&user_path, user_body).unwrap();
    std::fs::write(&project_path, project_body).unwrap();

    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(!untrusted.trust_project);
    assert_eq!(untrusted.subagent.max_depth, Some(2));
    assert_eq!(untrusted.subagent.timeout_ms, Some(500));
    assert_eq!(untrusted.subagent.max_concurrent, None);
    assert_eq!(untrusted.subagent.budget, None);

    std::fs::write(&user_path, format!("trust_project = true\n{user_body}")).unwrap();
    let trusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(trusted.trust_project);
    assert_eq!(trusted.subagent.max_depth, Some(2));
    assert_eq!(trusted.subagent.timeout_ms, Some(25));
    assert_eq!(trusted.subagent.max_concurrent, Some(9));
    assert_eq!(
        trusted
            .subagent
            .budget
            .as_ref()
            .and_then(|budget| budget.limit_tokens),
        Some(400)
    );

    std::fs::write(&project_path, "[subagent]\nmax_turns = 0\n").unwrap();
    std::fs::write(&user_path, user_body).unwrap();
    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert_eq!(untrusted.subagent.max_turns, None);
    std::fs::write(&user_path, format!("trust_project = true\n{user_body}")).unwrap();
    let error = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("max_turns must be at least 1"),
        "{error}"
    );
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn lua_extension_subagent_definitions_register_and_config_overlays_them() {
    let (_dir, workspace) = workspace();
    let ext_dir = workspace.join(".loom/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("defs.lua"),
        r#"
loom.register_subagent{
  name = "lint",
  description = "lint from extension",
  prompt = "LINT EXT PROMPT",
  tools = { "read" },
}
loom.register_subagent{
  name = "default",
  description = "lua default",
  prompt = "LUA DEFAULT PROMPT",
}
loom.register_subagent{
  name = "worker",
  description = "worker from extension",
  prompt = "EXT WORKER PROMPT",
  max_turns = 1,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    config.subagents.insert(
        "worker".to_string(),
        SubagentDefinitionConfig {
            description: "worker from config".to_string(),
            prompt: Some("CONFIG WORKER PROMPT".to_string()),
            max_turns: Some(3),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_lint",
            "delegate",
            json!({"prompt": "lint task", "subagent": "lint"}),
        )]),
        assistant_text("lint child done"),
        assistant_calls(vec![(
            "call_default",
            "delegate",
            json!({"prompt": "default task", "subagent": "default"}),
        )]),
        assistant_text("default child done"),
        assistant_calls(vec![(
            "call_worker",
            "delegate",
            json!({"prompt": "worker task", "subagent": "worker"}),
        )]),
        assistant_text("worker child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let delegate = session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    let description = delegate.description();
    assert!(
        description
            .lines()
            .any(|line| line == "lint: lint from extension"),
        "{description}"
    );
    assert!(
        description
            .lines()
            .any(|line| line == "worker: worker from config"),
        "{description}"
    );
    assert!(
        description
            .lines()
            .any(|line| line == "default: lua default"),
        "{description}"
    );

    assert_eq!(
        run(&mut session, "delegate extension definitions").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 7);
    let lint_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(lint_tools, vec!["read", "send_message"]);
    let lint_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(lint_system.contains("LINT EXT PROMPT"), "{lint_system}");
    let default_system = requests[3].system.as_deref().unwrap_or_default();
    assert!(
        default_system.contains("LUA DEFAULT PROMPT"),
        "{default_system}"
    );
    let worker_system = requests[5].system.as_deref().unwrap_or_default();
    assert!(
        worker_system.contains("CONFIG WORKER PROMPT"),
        "{worker_system}"
    );
    assert!(
        !worker_system.contains("EXT WORKER PROMPT"),
        "{worker_system}"
    );
}

#[cfg(feature = "scripting")]
fn delegate_description(session: &CodingSession) -> String {
    session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool")
        .description()
        .to_string()
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn reload_extensions_refreshes_lua_subagent_definitions() {
    let (_dir, workspace) = workspace();
    let ext_dir = workspace.join(".loom/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("defs.lua"),
        r#"
loom.register_subagent{ name = "lint", description = "lint v1" }
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert!(
        delegate_description(&session)
            .lines()
            .any(|line| line == "lint: lint v1")
    );
    assert!(!session.reload_extensions());
    std::fs::write(
        ext_dir.join("defs.lua"),
        r#"
loom.register_subagent{ name = "reviewer", description = "review v2" }
"#,
    )
    .unwrap();
    assert!(session.reload_extensions());
    let description = delegate_description(&session);
    assert!(
        description
            .lines()
            .any(|line| line == "reviewer: review v2"),
        "{description}"
    );
    assert!(
        !description.lines().any(|line| line.starts_with("lint:")),
        "{description}"
    );
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn invalid_extension_reload_keeps_previous_generation_and_registry() {
    let (_dir, workspace) = workspace();
    let ext_dir = workspace.join(".loom/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("defs.lua"),
        r#"
loom.register_command{ name = "version", execute = function() return "v1" end }
loom.register_subagent{ name = "lint", description = "lint v1" }
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let version = session.run_command("version", "").await.unwrap();
    assert_eq!(version, "v1");
    let description = delegate_description(&session);
    assert!(
        description.lines().any(|line| line == "lint: lint v1"),
        "{description}"
    );

    std::fs::write(
        ext_dir.join("defs.lua"),
        r#"
loom.register_command{ name = "version", execute = function() return "v2" end }
loom.register_subagent{ name = "reviewer", description = "review v2", model = "missing-model" }
"#,
    )
    .unwrap();
    let error = session.try_reload_extensions().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error.message.contains("unknown model `missing-model`"),
        "{error}"
    );
    let description = delegate_description(&session);
    assert!(
        description.lines().any(|line| line == "lint: lint v1"),
        "{description}"
    );
    assert!(
        !description
            .lines()
            .any(|line| line.starts_with("reviewer:")),
        "{description}"
    );
    let version = session.run_command("version", "").await.unwrap();
    assert_eq!(version, "v1");
    assert!(!session.reload_extensions());

    std::fs::write(
        ext_dir.join("defs.lua"),
        r#"
loom.register_command{ name = "version", execute = function() return "v3" end }
loom.register_subagent{ name = "reviewer", description = "review v3" }
"#,
    )
    .unwrap();
    assert!(session.try_reload_extensions().unwrap());
    let version = session.run_command("version", "").await.unwrap();
    assert_eq!(version, "v3");
    let description = delegate_description(&session);
    assert!(
        description
            .lines()
            .any(|line| line == "reviewer: review v3"),
        "{description}"
    );
    assert!(
        !description.lines().any(|line| line.starts_with("lint:")),
        "{description}"
    );
}
