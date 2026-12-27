use std::ffi::OsString;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use loom_coding_agent::config::Config;
use loom_coding_agent::frontend::tui::connect_in_process;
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
        self.saved.push((key, std::env::var_os(key)));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }

    fn remove(&mut self, key: &'static str) {
        self.saved.push((key, std::env::var_os(key)));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::remove_var(key) };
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
