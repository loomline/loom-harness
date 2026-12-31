use std::time::Duration;

use loom_coding_agent::config::Config;
use loom_coding_agent::frontend::tui::connect_in_process;
use tempfile::tempdir;

use crate::env_guard::EnvGuard;

fn test_config() -> Config {
    toml::from_str(
        r#"
model = "test-model"
provider = "openai"
permission_mode = "bypass"

[models.test-model]
provider = "openai"
"#,
    )
    .expect("valid config")
}

#[tokio::test]
async fn in_process_connection_initializes_and_loads_sessions() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config_dir = home.join(".loom");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.set("OPENAI_API_KEY", "test-key");
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");

    let (client, events, mut server) = connect_in_process(workspace.clone(), test_config())
        .await
        .expect("in-process connect");
    let initialized = client.initialize().await.expect("initialize");
    assert_eq!(
        initialized.protocol_version,
        loom_protocol::PROTOCOL_VERSION
    );
    let workspace_info = initialized.workspace.expect("workspace metadata");
    assert_eq!(workspace_info.root, workspace.display().to_string());
    assert_eq!(workspace_info.name.as_deref(), Some("ws"));

    let created = client.session_create(None).await.expect("session/create");
    let subscribed = client
        .session_subscribe(&created.session_id, None)
        .await
        .expect("session/subscribe");
    assert_eq!(subscribed.snapshot.session_id, created.session_id);
    assert_eq!(
        subscribed.snapshot.info.model.as_deref(),
        Some("test-model")
    );

    // Dropping the only client connection closes the duplex; the server task
    // must observe EOF and exit instead of staying detached.
    drop(client);
    drop(events);
    let joined = tokio::time::timeout(Duration::from_secs(5), &mut server)
        .await
        .expect("server exited after client disconnect")
        .expect("server task did not panic");
    joined.expect("server returned cleanly");
}
