mod extension_support;
mod seam_support;
mod session_support;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use loom_core::{CancellationToken, Message, ModelEvent};
use loom_runtime::mcp::{McpConfig, McpConnectPolicy, McpServerConfig, McpSettings};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use seam_support::{RecordingRebuildHook, shared_log};
use session_support::{TestEnv, bypass_config};

const FAKE_SERVER: &str = include_str!("fixtures/fake_mcp.py");

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn write_fake_script(env: &TestEnv) -> String {
    let script = env.dir.path().join("fake_mcp.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    script.to_string_lossy().into_owned()
}

fn write_fake_config(path: &Path, script: &str) {
    write_json(
        path,
        &json!({
            "mcpServers": {
                "fake": {"command": "python3", "args": [script]}
            }
        }),
    );
}

fn fake_settings(script: &str) -> McpSettings {
    McpSettings {
        servers: BTreeMap::from([(
            "fake".to_string(),
            McpServerConfig::command("python3", [script]),
        )]),
    }
}

fn text_provider() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]))
}

#[tokio::test]
async fn set_mcp_user_config_path_creates_manager_loads_tools_and_clears_config() {
    let env = TestEnv::new();
    let script = write_fake_script(&env);
    let user_path = env.dir.path().join("user-mcp.json");
    write_fake_config(&user_path, &script);
    let provider = text_provider();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options()
            .with_mcp_connect_policy(McpConnectPolicy::Eager),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(session.mcp_manager().is_none());

    assert!(
        !session
            .set_mcp_user_config_path(Some(user_path.clone()))
            .unwrap()
    );
    let manager = session.mcp_manager().expect("manager created");
    assert_eq!(manager.user_config_path(), Some(user_path.as_path()));
    assert!(matches!(manager.config(), McpConfig::Paths { .. }));
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(manager.statuses()[0].name, "fake");

    let reason = session
        .run_turn("connect", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    assert_eq!(
        session.toolkit().origin_of("mcp__fake__echo"),
        Some(loom_core::ToolOrigin::mcp("fake"))
    );

    assert!(session.set_mcp_user_config_path(None).unwrap());
    let manager = session.mcp_manager().expect("manager retained");
    assert_eq!(manager.user_config_path(), None);
    assert!(manager.settings().servers.is_empty());
    assert!(session.toolkit().origin_of("mcp__fake__echo").is_none());
    session.shutdown();
}

#[tokio::test]
async fn set_mcp_user_config_path_with_existing_manager_rebuilds_and_rolls_back() {
    let env = TestEnv::new();
    let script = write_fake_script(&env);
    let user_path = env.dir.path().join("user-mcp.json");
    let next_path = env.dir.path().join("next-mcp.json");
    write_fake_config(&user_path, &script);
    write_json(&next_path, &json!({}));
    let log = shared_log();
    let hook = Arc::new(RecordingRebuildHook::new("guard", log));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env
        .options()
        .with_mcp_config_paths(Some(user_path.clone()), None, false)
        .with_mcp_connect_policy(McpConnectPolicy::Eager);
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(text_provider()),
        options,
        RuntimeHooks::new().with_rebuild_hook(hook.clone()),
    )
    .unwrap();
    session
        .run_turn("connect", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        session.toolkit().origin_of("mcp__fake__echo"),
        Some(loom_core::ToolOrigin::mcp("fake"))
    );
    assert!(
        session
            .mcp_manager()
            .unwrap()
            .tools()
            .iter()
            .any(|tool| tool.name() == "mcp__fake__echo")
    );

    hook.set_reject(Some("mcp reload rejected"));
    let error = session
        .set_mcp_user_config_path(Some(next_path.clone()))
        .unwrap_err();
    assert!(error.to_string().contains("mcp reload rejected"), "{error}");
    let manager = session.mcp_manager().expect("manager retained");
    assert_eq!(manager.user_config_path(), Some(user_path.as_path()));
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(manager.statuses()[0].name, "fake");
    assert_eq!(
        session.toolkit().origin_of("mcp__fake__echo"),
        Some(loom_core::ToolOrigin::mcp("fake"))
    );

    hook.set_reject(None);
    assert!(
        session
            .set_mcp_user_config_path(Some(next_path.clone()))
            .unwrap()
    );
    let manager = session.mcp_manager().expect("manager retained");
    assert_eq!(manager.user_config_path(), Some(next_path.as_path()));
    assert!(manager.settings().servers.is_empty());
    assert!(session.toolkit().origin_of("mcp__fake__echo").is_none());
    session.shutdown();
}

#[test]
fn set_mcp_user_config_path_rejects_injected_settings_and_bad_files() {
    let env = TestEnv::new();
    let script = write_fake_script(&env);
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let options = env.options().with_mcp_settings(fake_settings(&script));
    let mut session = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let injected = session.mcp_manager().expect("injected manager");
    assert!(matches!(injected.config(), McpConfig::Settings(_)));
    let before = injected.config().clone();
    let error = session
        .set_mcp_user_config_path(Some(env.dir.path().join("unused.json")))
        .unwrap_err();
    assert!(error.to_string().contains("injected"), "{error}");
    assert_eq!(session.mcp_manager().unwrap().config(), &before);
    let error = session.set_mcp_user_config_path(None).unwrap_err();
    assert!(error.to_string().contains("injected"), "{error}");
    assert_eq!(session.mcp_manager().unwrap().config(), &before);

    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut clean = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();
    let bad_path = env.dir.path().join("bad-mcp.json");
    std::fs::write(&bad_path, "{not json").unwrap();
    let error = clean.set_mcp_user_config_path(Some(bad_path)).unwrap_err();
    assert!(error.to_string().contains("parse"), "{error}");
    assert!(clean.mcp_manager().is_none());
    let empty = env.dir.path().join("empty-mcp.json");
    write_json(&empty, &json!({"mcpServers": {}}));
    assert!(!clean.set_mcp_user_config_path(Some(empty)).unwrap());
    assert_eq!(
        clean.mcp_manager().unwrap().user_config_path(),
        Some(env.dir.path().join("empty-mcp.json").as_path())
    );
    assert!(clean.mcp_manager().unwrap().settings().servers.is_empty());
    assert!(
        !clean
            .set_mcp_user_config_path(Some(env.dir.path().join("empty-mcp.json")))
            .unwrap()
    );
}
