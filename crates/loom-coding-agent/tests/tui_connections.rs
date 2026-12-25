#![cfg(unix)]

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use loom_coding_agent::config::Config;
use loom_coding_agent::frontend::connections::{
    LocalWorkspace, TuiLaunch, open_connections, resolve_tui_settings,
};
use loom_tui::SessionTarget;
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

const TEST_CONFIG: &str = r#"
model = "test-model"
provider = "openai"
permission_mode = "bypass"

[models.test-model]
provider = "openai"
"#;

fn test_config() -> Config {
    toml::from_str(TEST_CONFIG).expect("valid config")
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn remote_app_server_command(home: &Path, workspace: &Path, pid_file: &Path) -> String {
    let loom = env!("CARGO_BIN_EXE_loom");
    let config_dir = home.join(".config/loom");
    format!(
        "unset LOOM_MODEL LOOM_PROVIDER LOOM_BASE_URL; export HOME={home}; export LOOM_CONFIG_DIR={config}; export OPENAI_API_KEY=test-key; echo $$ >> {pids}; exec {loom} --app-server --workspace {workspace}",
        home = sh_quote(home),
        config = sh_quote(&config_dir),
        pids = sh_quote(pid_file),
        loom = sh_quote(Path::new(loom)),
        workspace = sh_quote(workspace),
    )
}

fn remote_sleep_command(pid_file: &Path) -> String {
    format!("echo $$ >> {}; exec sleep 30", sh_quote(pid_file))
}

fn launch(
    local_workspaces: Vec<LocalWorkspace>,
    connects: Vec<String>,
    resume: Option<String>,
) -> TuiLaunch {
    let settings = resolve_tui_settings(&Config::default()).expect("settings");
    TuiLaunch {
        local_workspaces,
        connects,
        resume,
        model_override: Some("alt-model".to_string()),
        settings,
    }
}

fn read_pids(path: &Path) -> Vec<u32> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

async fn wait_for_pids(path: &Path, expected: usize) -> Vec<u32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pids = read_pids(path);
        if pids.len() >= expected {
            return pids;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected} pid(s) in {}; saw {pids:?}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only probes process existence.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn kill_pid(pid: u32) {
    // SAFETY: sending SIGKILL to a pid this test spawned.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

async fn wait_for_pid_gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while pid_alive(pid) {
        assert!(Instant::now() < deadline, "pid {pid} did not exit");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn remote_connect_spawns_app_server_and_reconnects() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config_dir = home.join(".config/loom");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(config_dir.join("config.toml"), TEST_CONFIG).unwrap();
    let pid_file = dir.path().join("pids");
    let command = remote_app_server_command(&home, &workspace, &pid_file);

    let mut opened = open_connections(&launch(Vec::new(), vec![command], None))
        .await
        .expect("open remote connection");
    let connections = opened.take_connections();
    assert_eq!(connections.len(), 1);
    let connection = connections.into_iter().next().unwrap();
    assert_eq!(connection.id, "remote-1");
    assert_eq!(connection.workspace, None);
    assert_eq!(connection.start, SessionTarget::New { model: None });
    assert_eq!(connection.model_override.as_deref(), Some("alt-model"));
    assert!(connection.reconnect.is_some());
    assert!(!connection.label.is_empty());
    assert!(connection.label.chars().count() <= 40);
    assert!(!connection.label.contains('\n'));

    let initialized = connection.client.initialize().await.expect("initialize");
    let info = initialized.workspace.expect("workspace info");
    assert_eq!(info.root, workspace.display().to_string());
    assert_eq!(info.name.as_deref(), Some("ws"));
    connection
        .client
        .session_create(None)
        .await
        .expect("session/create");

    let pids = wait_for_pids(&pid_file, 1).await;
    let old_pid = pids[0];
    assert!(pid_alive(old_pid));
    kill_pid(old_pid);

    let reconnector = connection.reconnect.clone().expect("reconnector");
    let (new_client, new_events) = reconnector.reconnect().await.expect("reconnect");
    let reinitialized = new_client.initialize().await.expect("reinitialize");
    let info = reinitialized
        .workspace
        .expect("workspace info after reconnect");
    assert_eq!(info.root, workspace.display().to_string());
    new_client
        .session_create(None)
        .await
        .expect("session/create after reconnect");

    let pids = wait_for_pids(&pid_file, 2).await;
    let new_pid = pids[1];
    assert_ne!(new_pid, old_pid);
    assert!(pid_alive(new_pid));
    assert!(!pid_alive(old_pid));

    drop(new_client);
    drop(new_events);
    drop(reconnector);
    drop(connection);
    opened.finish().await.expect("finish");
    wait_for_pid_gone(new_pid).await;
}

#[tokio::test]
async fn dropping_opened_tui_kills_remote_children() {
    let dir = tempdir().unwrap();
    let pid_file = dir.path().join("pids");
    let command = remote_sleep_command(&pid_file);
    let opened = open_connections(&launch(Vec::new(), vec![command], None))
        .await
        .expect("open remote connection");
    let pids = wait_for_pids(&pid_file, 1).await;
    let pid = pids[0];
    assert!(pid_alive(pid));
    drop(opened);
    wait_for_pid_gone(pid).await;
}

#[tokio::test]
async fn multi_local_connections_have_distinct_identities_and_start_targets() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config_dir = home.join(".config/loom");
    let first = dir.path().join("ws-one");
    let second = dir.path().join("ws-two");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.set("OPENAI_API_KEY", "test-key");
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");

    let launch = launch(
        vec![
            LocalWorkspace {
                workspace: first.clone(),
                config: test_config(),
            },
            LocalWorkspace {
                workspace: second.clone(),
                config: test_config(),
            },
        ],
        Vec::new(),
        Some("session-1".to_string()),
    );
    let mut opened = open_connections(&launch)
        .await
        .expect("open local connections");
    let connections = opened.take_connections();
    assert_eq!(connections.len(), 2);
    assert_eq!(connections[0].id, "local-1");
    assert_eq!(connections[1].id, "local-2");
    assert_eq!(connections[0].label, first.display().to_string());
    assert_eq!(connections[0].workspace, Some(first.display().to_string()));
    assert_eq!(connections[1].label, second.display().to_string());
    assert_eq!(connections[1].workspace, Some(second.display().to_string()));
    assert_eq!(
        connections[0].start,
        SessionTarget::Resume("session-1".to_string())
    );
    assert_eq!(connections[1].start, SessionTarget::New { model: None });
    assert_eq!(connections[0].model_override.as_deref(), Some("alt-model"));
    assert_eq!(connections[1].model_override.as_deref(), Some("alt-model"));
    assert!(connections[0].reconnect.is_none());
    assert!(connections[1].reconnect.is_none());

    drop(connections);
    opened.finish().await.expect("finish");
}

#[test]
fn resolve_tui_settings_distinguishes_builtin_modes_from_custom_theme_names() {
    let default_settings = resolve_tui_settings(&Config::default()).unwrap();
    assert_eq!(default_settings.theme_mode, loom_tui::ThemeMode::Auto);
    assert_eq!(default_settings.theme_name, None);

    let light_cfg: Config = toml::from_str("[ui]\ntheme = \"  Light \"\n").unwrap();
    let light_settings = resolve_tui_settings(&light_cfg).unwrap();
    assert_eq!(light_settings.theme_mode, loom_tui::ThemeMode::Light);
    assert_eq!(light_settings.theme_name, None);

    let custom_cfg: Config = toml::from_str("[ui]\ntheme = \"Solarized-Dark\"\n").unwrap();
    let custom_settings = resolve_tui_settings(&custom_cfg).unwrap();
    assert_eq!(custom_settings.theme_mode, loom_tui::ThemeMode::Auto);
    assert_eq!(
        custom_settings.theme_name.as_deref(),
        Some("Solarized-Dark")
    );
}
