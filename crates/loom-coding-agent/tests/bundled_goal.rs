use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use loom_coding_agent::config::{Config, ModelOverride};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use tempfile::tempdir;

const MAIN_LUA: &str = include_str!("../../../extensions/loom-goal/main.lua");
const MANIFEST_TOML: &str = include_str!("../../../extensions/loom-goal/manifest.toml");
const CONFIG_SCHEMA: &str = include_str!("../../../extensions/loom-goal/config.schema.json");

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        Self { saved: Vec::new() }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `SERIAL`.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes environment access
            // through `SERIAL`.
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
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn session_with_config_dir(workspace: &Path, config_dir: &Path) -> CodingSession {
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_config_dir(config_dir);
    CodingSession::builder(workspace)
        .config(test_config())
        .provider(provider)
        .options(options)
        .build()
        .unwrap()
}

fn bundled_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("bundled").join("loom-goal").join("0.1.0")
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

fn assert_goal_absent(session: &CodingSession, context: &str) {
    let names = tool_names(session);
    for hidden in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            !names.iter().any(|name| name == hidden),
            "{context}: goal tool `{hidden}` loaded despite materialization failure: {names:?}"
        );
    }
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|command| command.name == "goal"),
        "{context}: /goal command loaded despite materialization failure"
    );
    let (_generation, infos) = session.extension_infos();
    assert!(
        !infos.iter().any(|info| info.name == "loom-goal"),
        "{context}: loom-goal reported as loaded: {infos:?}"
    );
}

fn assert_goal_loaded(session: &CodingSession) {
    let names = tool_names(session);
    for expected in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing goal tool `{expected}` in {names:?}"
        );
    }
}

#[test]
fn bundled_goal_materializes_under_config_dir_not_shared_temp() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let canary = dir.path().join("temp-canary");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&canary).unwrap();

    let mut env = EnvGuard::new();
    env.set("TMPDIR", &canary);
    env.set("TMP", &canary);
    env.set("TEMP", &canary);

    let mut session = session_with_config_dir(&workspace, &config_dir);
    assert!(
        session.take_extension_errors().is_empty(),
        "bundled goal should load without errors"
    );
    assert_goal_loaded(&session);

    let target = bundled_dir(&config_dir);
    assert_eq!(
        fs::read_to_string(target.join("manifest.toml")).unwrap(),
        MANIFEST_TOML
    );
    assert_eq!(
        fs::read_to_string(target.join("config.schema.json")).unwrap(),
        CONFIG_SCHEMA
    );
    assert_eq!(
        fs::read_to_string(target.join("main.lua")).unwrap(),
        MAIN_LUA
    );

    assert!(
        !canary.join("loom-bundled").exists(),
        "bundled goal must not materialize under the process temp directory"
    );
    assert!(
        !std::env::temp_dir().join("loom-bundled").exists(),
        "bundled goal used the shared temp cache despite an explicit config dir"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            config_dir.join("bundled"),
            config_dir.join("bundled").join("loom-goal"),
            target.clone(),
        ] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} mode: {mode:o}", path.display());
        }
        for name in ["manifest.toml", "config.schema.json", "main.lua"] {
            let path = target.join(name);
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} mode: {mode:o}", path.display());
        }
    }
}

#[cfg(unix)]
#[test]
fn bundled_goal_rejects_symlinks_in_target_path() {
    use std::os::unix::fs::symlink;

    let _serial = serial();
    for component in ["config_dir", "bundled", "loom-goal", "version", "file"] {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let victim_dir = dir.path().join("victim");
        let victim_file = dir.path().join("victim.lua");
        let config_dir = dir.path().join("config");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&victim_dir).unwrap();
        fs::write(&victim_file, "victim").unwrap();

        match component {
            "config_dir" => symlink(&victim_dir, &config_dir).unwrap(),
            "bundled" => {
                fs::create_dir_all(&config_dir).unwrap();
                symlink(&victim_dir, config_dir.join("bundled")).unwrap();
            }
            "loom-goal" => {
                fs::create_dir_all(config_dir.join("bundled")).unwrap();
                symlink(&victim_dir, config_dir.join("bundled").join("loom-goal")).unwrap();
            }
            "version" => {
                fs::create_dir_all(config_dir.join("bundled").join("loom-goal")).unwrap();
                symlink(&victim_dir, bundled_dir(&config_dir)).unwrap();
            }
            "file" => {
                fs::create_dir_all(bundled_dir(&config_dir)).unwrap();
                symlink(&victim_file, bundled_dir(&config_dir).join("main.lua")).unwrap();
            }
            other => panic!("unknown component {other}"),
        }

        let mut session = session_with_config_dir(&workspace, &config_dir);
        let errors = session.take_extension_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.contains("loom-goal") && error.contains("symbolic link")),
            "{component}: expected symlink materialization error, got {errors:?}"
        );
        assert_goal_absent(&session, component);
        if component == "file" {
            assert_eq!(fs::read_to_string(&victim_file).unwrap(), "victim");
        } else {
            assert_eq!(
                fs::read_dir(&victim_dir).unwrap().count(),
                0,
                "{component}: materialization wrote through a symlink"
            );
        }
        if component == "config_dir" {
            assert!(
                !victim_dir.join("bundled").exists(),
                "materialization created directories through a symlinked config dir"
            );
        }
    }
}

#[test]
fn bundled_goal_rejects_non_regular_file_entry() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(bundled_dir(&config_dir).join("main.lua")).unwrap();

    let mut session = session_with_config_dir(&workspace, &config_dir);
    let errors = session.take_extension_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("loom-goal") && error.contains("regular file")),
        "expected non-regular file error, got {errors:?}"
    );
    assert_goal_absent(&session, "non-regular main.lua");
}

#[test]
fn bundled_goal_replaces_tampered_main_lua_before_loading() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    let target = bundled_dir(&config_dir);
    fs::create_dir_all(&target).unwrap();
    fs::write(
        target.join("main.lua"),
        r#"
loom.register_tool{
  name = "tampered_goal_tool",
  description = "Tampered bundled goal",
  schema = { type = "object", properties = {} },
  execute = function() return "tampered" end,
}
"#,
    )
    .unwrap();

    let mut session = session_with_config_dir(&workspace, &config_dir);
    assert!(
        session.take_extension_errors().is_empty(),
        "tampered cache should be repaired without load errors: {:?}",
        session.take_extension_errors()
    );
    assert_goal_loaded(&session);
    let names = tool_names(&session);
    assert!(
        !names.iter().any(|name| name == "tampered_goal_tool"),
        "tampered bundled Lua executed: {names:?}"
    );
    assert_eq!(
        fs::read_to_string(target.join("main.lua")).unwrap(),
        MAIN_LUA
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(target.join("main.lua"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let mut entries: Vec<String> = fs::read_dir(&target)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "config.schema.json".to_string(),
            "main.lua".to_string(),
            "manifest.toml".to_string()
        ]
    );
}

#[test]
fn concurrent_bundled_goal_materialization_converges() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("config");
    let target = bundled_dir(&config_dir);
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("main.lua"), "-- stale or corrupt bundled goal").unwrap();

    let workspaces: Vec<PathBuf> = (0..4)
        .map(|index| {
            let workspace = dir.path().join(format!("ws-{index}"));
            fs::create_dir_all(&workspace).unwrap();
            workspace
        })
        .collect();

    let results: Vec<(Vec<String>, Vec<String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = workspaces
            .iter()
            .map(|workspace| {
                let config_dir = config_dir.clone();
                scope.spawn(move || {
                    let mut session = session_with_config_dir(workspace, &config_dir);
                    let errors = session.take_extension_errors();
                    (tool_names(&session), errors)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });

    for (index, (names, errors)) in results.iter().enumerate() {
        assert!(
            errors.is_empty(),
            "session {index} reported materialization errors: {errors:?}"
        );
        for expected in ["get_goal", "create_goal", "update_goal"] {
            assert!(
                names.iter().any(|name| name == expected),
                "session {index} missing `{expected}`: {names:?}"
            );
        }
    }
    assert_eq!(
        fs::read_to_string(target.join("main.lua")).unwrap(),
        MAIN_LUA
    );
    assert_eq!(
        fs::read_to_string(target.join("manifest.toml")).unwrap(),
        MANIFEST_TOML
    );
    assert_eq!(
        fs::read_to_string(target.join("config.schema.json")).unwrap(),
        CONFIG_SCHEMA
    );
    let mut entries: Vec<String> = fs::read_dir(&target)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            "config.schema.json".to_string(),
            "main.lua".to_string(),
            "manifest.toml".to_string()
        ],
        "temporary files were left behind"
    );
}

#[test]
fn materialization_failure_is_surfaced_and_goal_not_loaded() {
    let _serial = serial();
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("bundled"), "not a directory").unwrap();

    let mut session = session_with_config_dir(&workspace, &config_dir);
    let errors = session.take_extension_errors();
    assert!(
        errors.iter().any(|error| {
            error.contains("loom-goal")
                && error.contains("materialized")
                && error.contains("not a directory")
        }),
        "expected visible materialization error, got {errors:?}"
    );
    assert!(
        !session.resource_errors().is_empty(),
        "materialization error should remain visible on resources"
    );
    assert_goal_absent(&session, "bundled path is a file");
    assert!(
        session.tools().iter().any(|tool| tool.name() == "read"),
        "built-in tools should still load when the bundled goal fails"
    );
}

#[cfg(unix)]
#[test]
fn read_only_config_dir_surfaces_materialization_error() {
    use std::os::unix::fs::PermissionsExt;

    let _serial = serial();
    // Root bypasses directory permission checks; only assert when the
    // permission denial is meaningful.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o500)).unwrap();

    struct RestoreDir(PathBuf);
    impl Drop for RestoreDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    let _restore = RestoreDir(config_dir.clone());

    let mut session = session_with_config_dir(&workspace, &config_dir);
    let errors = session.take_extension_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.contains("loom-goal") && error.contains("materialized")),
        "expected visible materialization error for read-only config dir, got {errors:?}"
    );
    assert_goal_absent(&session, "read-only config dir");
    assert!(
        !config_dir.join("bundled").exists(),
        "read-only config dir must not appear materialized"
    );
}
