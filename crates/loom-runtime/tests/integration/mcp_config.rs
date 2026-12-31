use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loom_core::ErrorKind;
use loom_mcp::{OAuthToken, OAuthTokenStore};
use loom_runtime::mcp::{
    FileOAuthTokenStore, McpConfig, McpManager, McpServerConfig, McpServerState, McpSettings,
    add_user_server, load_mcp_config, load_mcp_file, remove_user_server, set_user_server_disabled,
    validate_server_config,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn user_config_path(dir: &Path) -> PathBuf {
    dir.join("mcp.json")
}

fn project_config_path(workspace: &Path) -> PathBuf {
    workspace.join("host-state").join("mcp.json")
}

fn command_config(command: &str) -> McpServerConfig {
    McpServerConfig {
        command: Some(command.to_string()),
        args: vec!["--serve".to_string()],
        env: BTreeMap::from([("TOKEN".to_string(), "abc".to_string())]),
        url: None,
        headers: BTreeMap::new(),
        disabled: false,
        trust_annotations: false,
        ..McpServerConfig::default()
    }
}

#[test]
fn missing_files_yield_no_servers() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let user = user_config_path(&dir.path().join("user"));
    let project = project_config_path(&workspace);
    let settings = load_mcp_config(Some(&user), Some(&project), true).unwrap();
    assert!(settings.servers.is_empty());
    assert_eq!(
        load_mcp_file(&dir.path().join("absent.json")).unwrap(),
        None
    );
    let no_user = load_mcp_config(None, Some(&project), true).unwrap();
    assert!(no_user.servers.is_empty());
}

#[test]
fn loads_stdio_and_http_entries_with_fields() {
    let dir = tempdir().unwrap();
    let path = user_config_path(dir.path());
    write_json(
        &path,
        &json!({
            "mcpServers": {
                "local": {
                    "command": "python3",
                    "args": ["server.py"],
                    "env": {"K": "V"}
                },
                "remote": {
                    "url": "https://example.invalid/mcp",
                    "headers": {"Authorization": "Bearer t"}
                },
                "off": {
                    "command": "false",
                    "disabled": true
                }
            }
        }),
    );
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert_eq!(settings.servers.len(), 3);
    let local = &settings.servers["local"];
    assert_eq!(local.command.as_deref(), Some("python3"));
    assert_eq!(local.args, vec!["server.py"]);
    assert_eq!(local.env.get("K").map(String::as_str), Some("V"));
    assert_eq!(local.url, None);
    assert!(!local.disabled);
    let remote = &settings.servers["remote"];
    assert_eq!(remote.url.as_deref(), Some("https://example.invalid/mcp"));
    assert_eq!(
        remote.headers.get("Authorization").map(String::as_str),
        Some("Bearer t")
    );
    assert!(settings.servers["off"].disabled);
}

#[test]
fn user_and_project_merge_with_project_precedence_only_when_trusted() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let user_dir = dir.path().join("user");
    let user_path = user_config_path(&user_dir);
    write_json(
        &user_path,
        &json!({
            "mcpServers": {
                "shared": {"command": "user-shared"},
                "user-only": {"command": "user-only"},
                "project-disables": {"command": "user-keep"}
            }
        }),
    );
    let project_path = project_config_path(&workspace);
    write_json(
        &project_path,
        &json!({
            "mcpServers": {
                "shared": {"url": "https://project.invalid/mcp"},
                "project-only": {"command": "project-only"},
                "project-disables": {"command": "override", "disabled": true}
            }
        }),
    );
    // A default `.loom` directory is not one of the host-supplied paths.
    write_json(
        &workspace.join(".loom").join("mcp.json"),
        &json!({"mcpServers": {"wrong-dir": {"command": "must-not-load"}}}),
    );

    let untrusted = load_mcp_config(Some(&user_path), Some(&project_path), false).unwrap();
    assert_eq!(untrusted.servers.len(), 3);
    assert_eq!(
        untrusted.servers["shared"].command.as_deref(),
        Some("user-shared")
    );
    assert!(!untrusted.servers.contains_key("project-only"));
    assert!(!untrusted.servers.contains_key("wrong-dir"));

    let trusted = load_mcp_config(Some(&user_path), Some(&project_path), true).unwrap();
    assert_eq!(trusted.servers.len(), 4);
    assert_eq!(
        trusted.servers["shared"].url.as_deref(),
        Some("https://project.invalid/mcp")
    );
    assert_eq!(trusted.servers["shared"].command, None);
    assert_eq!(
        trusted.servers["project-only"].command.as_deref(),
        Some("project-only")
    );
    assert!(trusted.servers["project-disables"].disabled);
    assert_eq!(
        trusted.servers["project-disables"].command.as_deref(),
        Some("override")
    );
    assert!(!trusted.servers.contains_key("wrong-dir"));
}

#[test]
fn malformed_files_and_entries_fail_with_path_and_name() {
    let dir = tempdir().unwrap();
    let path = user_config_path(dir.path());

    std::fs::write(&path, "{not json").unwrap();
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(&path.display().to_string()));
    assert!(error.message.contains("failed to parse MCP config"));

    write_json(&path, &json!({"mcpServers": []}));
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("mcpServers"));

    write_json(&path, &json!({"mcpServers": {"bad": "not-an-object"}}));
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad"));
    assert!(error.message.contains(&path.display().to_string()));

    write_json(
        &path,
        &json!({"mcpServers": {"bad-args": {"command": "x", "args": "nope"}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad-args"));
    assert!(error.message.contains(&path.display().to_string()));

    write_json(
        &path,
        &json!({"mcpServers": {"bad-env": {"command": "x", "env": {"K": 1}}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad-env"));
}

#[test]
fn entry_requires_exactly_one_of_command_or_url() {
    let dir = tempdir().unwrap();
    let path = user_config_path(dir.path());

    write_json(&path, &json!({"mcpServers": {"neither": {"args": ["x"]}}}));
    let error = load_mcp_config(Some(&path), None, false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("neither"));
    assert!(error.message.contains(&path.display().to_string()));
    assert!(error.message.contains("command"));
    assert!(error.message.contains("url"));

    write_json(&path, &json!({"mcpServers": {"blank": {"command": "  "}}}));
    let error = load_mcp_config(Some(&path), None, false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("blank"));

    write_json(
        &path,
        &json!({"mcpServers": {"both": {"command": "x", "url": "https://a"}}}),
    );
    let error = load_mcp_config(Some(&path), None, false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("both"));

    let config = McpServerConfig::default();
    let error = validate_server_config(&path, "manual", &config).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("manual"));
}

#[test]
fn add_replace_remove_user_servers_preserves_other_content() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("nested").join("host-mcp.json");
    write_json(
        &path,
        &json!({
            "mcpServers": {"keep": {"command": "keep"}},
            "other": {"note": "preserved"}
        }),
    );

    let replaced = add_user_server(&path, "demo", &command_config("demo-bin")).unwrap();
    assert!(!replaced);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["other"]["note"], "preserved");
    assert_eq!(raw["mcpServers"]["keep"]["command"], "keep");
    assert_eq!(raw["mcpServers"]["demo"]["command"], "demo-bin");
    assert_eq!(raw["mcpServers"]["demo"]["args"], json!(["--serve"]));
    assert_eq!(raw["mcpServers"]["demo"]["env"]["TOKEN"], "abc");
    assert!(raw["mcpServers"]["demo"].get("disabled").is_none());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with("\n"), "{text}");
    assert!(text.contains("\n  "), "{text}");
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let replaced =
        add_user_server(&path, "demo", &McpServerConfig::url("https://x.invalid")).unwrap();
    assert!(replaced);
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert_eq!(
        settings.servers["demo"].url.as_deref(),
        Some("https://x.invalid")
    );
    assert_eq!(settings.servers["demo"].command, None);
    assert!(settings.servers.contains_key("keep"));

    assert!(!remove_user_server(&path, "missing").unwrap());
    assert!(remove_user_server(&path, "demo").unwrap());
    assert!(!remove_user_server(&path, "demo").unwrap());
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert!(settings.servers.contains_key("keep"));
    assert!(!settings.servers.contains_key("demo"));
}

#[test]
fn add_creates_missing_directory_and_remove_missing_file_is_noop() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("deep").join("config").join("host-mcp.json");
    assert!(!remove_user_server(&path, "anything").unwrap());
    assert!(!add_user_server(&path, "one", &command_config("one-bin")).unwrap());
    assert!(path.exists());
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert_eq!(settings.servers["one"].command.as_deref(), Some("one-bin"));
}

#[test]
fn disable_enable_edit_user_file_and_copy_project_fallback() {
    let dir = tempdir().unwrap();
    let path = user_config_path(dir.path());
    write_json(
        &path,
        &json!({"mcpServers": {"demo": {"command": "demo-bin"}}}),
    );

    let created = set_user_server_disabled(&path, "demo", true, None).unwrap();
    assert!(!created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["demo"]["disabled"], true);
    assert_eq!(raw["mcpServers"]["demo"]["command"], "demo-bin");

    let created = set_user_server_disabled(&path, "demo", false, None).unwrap();
    assert!(!created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["demo"].get("disabled").is_none());
    assert_eq!(raw["mcpServers"]["demo"]["command"], "demo-bin");

    let fallback = command_config("project-bin");
    let created = set_user_server_disabled(&path, "from-project", true, Some(&fallback)).unwrap();
    assert!(created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["from-project"]["command"], "project-bin");
    assert_eq!(raw["mcpServers"]["from-project"]["disabled"], true);

    let created = set_user_server_disabled(&path, "from-project", false, Some(&fallback)).unwrap();
    assert!(!created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["from-project"].get("disabled").is_none());

    let error = set_user_server_disabled(&path, "unknown", true, None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("unknown"));
}

#[test]
fn manager_rejects_malformed_config_at_construction() {
    let dir = tempdir().unwrap();
    let path = user_config_path(dir.path());
    std::fs::write(&path, "[]").unwrap();
    let error = match McpManager::new(McpConfig::paths(Some(path.clone()), None, false)) {
        Ok(_) => panic!("malformed config must fail construction"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(&path.display().to_string()));
}

#[test]
fn manager_with_no_servers_reports_empty_state() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let user_path = user_config_path(dir.path());
    let project_path = project_config_path(&workspace);
    let manager = McpManager::new(McpConfig::paths(
        Some(user_path.clone()),
        Some(project_path.clone()),
        false,
    ))
    .unwrap();
    assert!(manager.settings().servers.is_empty());
    assert!(manager.tools().is_empty());
    assert!(manager.groups().is_empty());
    assert!(manager.statuses().is_empty());
    let text = manager.status_text();
    assert!(text.contains("no MCP servers configured"), "{text}");
    assert!(text.contains(&user_path.display().to_string()), "{text}");
    assert_eq!(manager.project_config_path(), Some(project_path.as_path()));
    assert_eq!(manager.user_config_path(), Some(user_path.as_path()));
}

#[test]
fn manager_status_lists_disabled_servers_without_connecting() {
    let dir = tempdir().unwrap();
    write_json(
        &user_config_path(dir.path()),
        &json!({"mcpServers": {"off": {"command": "never-runs", "disabled": true}}}),
    );
    let manager = McpManager::new(McpConfig::paths(
        Some(user_config_path(dir.path())),
        None,
        false,
    ))
    .unwrap();
    assert_eq!(manager.statuses().len(), 1);
    assert!(manager.statuses()[0].disabled);
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    assert_eq!(manager.status_text(), "off: disabled");
}

#[test]
fn manager_reads_project_config_without_user_config_dir() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let project_path = project_config_path(&workspace);
    write_json(
        &project_path,
        &json!({"mcpServers": {"off": {"command": "never-runs", "disabled": true}}}),
    );
    let manager =
        McpManager::new(McpConfig::paths(None, Some(project_path.clone()), true)).unwrap();
    assert!(manager.settings().servers.contains_key("off"));
    assert_eq!(manager.user_config_path(), None);
    assert_eq!(manager.status_text(), "off: disabled");

    let untrusted =
        McpManager::new(McpConfig::paths(None, Some(project_path.clone()), false)).unwrap();
    assert!(untrusted.settings().servers.is_empty());
    let text = untrusted.status_text();
    assert!(text.contains(&project_path.display().to_string()), "{text}");
}

#[test]
fn set_user_config_path_reloads_settings() {
    let dir = tempdir().unwrap();
    let user_dir = dir.path().join("user");
    let user_path = user_config_path(&user_dir);
    write_json(
        &user_path,
        &json!({"mcpServers": {"off": {"command": "never-runs", "disabled": true}}}),
    );
    let mut manager = McpManager::new(McpConfig::paths(None, None, false)).unwrap();
    assert!(manager.statuses().is_empty());
    manager
        .set_user_config_path(Some(user_path.clone()))
        .unwrap();
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(manager.user_config_path(), Some(user_path.as_path()));
    manager.set_user_config_path(None).unwrap();
    assert!(manager.statuses().is_empty());
}

#[test]
fn manager_uses_host_chosen_config_file_paths() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("custom-user-config.json");
    let project_path = dir.path().join("custom-project-config.json");
    write_json(
        &user_path,
        &json!({"mcpServers": {"user-off": {"command": "never-runs", "disabled": true}}}),
    );
    write_json(
        &project_path,
        &json!({"mcpServers": {"project-off": {"command": "never-runs", "disabled": true}}}),
    );
    let manager = McpManager::new(McpConfig::paths(
        Some(user_path.clone()),
        Some(project_path.clone()),
        true,
    ))
    .unwrap();
    let names: Vec<String> = manager
        .statuses()
        .into_iter()
        .map(|status| status.name)
        .collect();
    assert_eq!(
        names,
        vec!["project-off".to_string(), "user-off".to_string()]
    );
    assert_eq!(manager.user_config_path(), Some(user_path.as_path()));
    assert_eq!(manager.project_config_path(), Some(project_path.as_path()));
}

#[test]
fn injected_settings_validate_and_cannot_reload_files() {
    let settings = McpSettings {
        servers: BTreeMap::from([(
            "off".to_string(),
            McpServerConfig {
                command: Some("never-runs".to_string()),
                disabled: true,
                ..McpServerConfig::default()
            },
        )]),
    };
    let mut manager = McpManager::new(McpConfig::settings(settings)).unwrap();
    assert_eq!(manager.statuses().len(), 1);
    assert_eq!(manager.user_config_path(), None);
    assert_eq!(manager.project_config_path(), None);
    assert_eq!(manager.status_text(), "off: disabled");
    let reload_error = manager.reload().unwrap_err();
    assert_eq!(reload_error.kind, ErrorKind::Config);
    assert!(reload_error.message.contains("injected"), "{reload_error}");
    let path_error = manager.set_user_config_path(None).unwrap_err();
    assert_eq!(path_error.kind, ErrorKind::Config);
    assert!(path_error.message.contains("injected"), "{path_error}");

    let invalid = McpSettings {
        servers: BTreeMap::from([("bad".to_string(), McpServerConfig::default())]),
    };
    let error = match McpManager::new(McpConfig::settings(invalid)) {
        Ok(_) => panic!("invalid injected settings must fail construction"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad"), "{error}");
}

#[test]
fn mcp_url_requires_https_or_loopback_http() {
    let dir = tempdir().unwrap();
    let path = user_config_path(dir.path());
    for bad in [
        "http://example.com/mcp",
        "http://localhost.evil.com/mcp",
        "ws://localhost/mcp",
        "ftp://localhost/mcp",
        "not-a-url",
    ] {
        write_json(&path, &json!({"mcpServers": {"bad": {"url": bad}}}));
        let error = load_mcp_config(Some(&path), None, false).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "url {bad}");
        assert!(error.message.contains("bad"), "{}", error.message);
        assert!(
            error.message.contains("https") || error.message.contains("url"),
            "{}",
            error.message
        );
    }
    for good in [
        "https://example.com/mcp",
        "http://localhost:8080/mcp",
        "http://127.0.0.1:9000/mcp",
        "http://[::1]:9000/mcp",
    ] {
        write_json(&path, &json!({"mcpServers": {"good": {"url": good}}}));
        assert!(
            load_mcp_config(Some(&path), None, false).is_ok(),
            "url {good} should be accepted"
        );
    }
    let error = validate_server_config(
        &path,
        "manual",
        &McpServerConfig::url("http://plain.example/mcp"),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("manual"));
    assert!(
        add_user_server(
            &path,
            "added",
            &McpServerConfig::url("http://plain.example/mcp")
        )
        .is_err()
    );
}

#[test]
fn file_oauth_token_store_roundtrips_binds_endpoint_and_clears() {
    let dir = tempdir().unwrap();
    let store = FileOAuthTokenStore::for_config_dir(dir.path());
    assert_eq!(store.path(), dir.path().join("mcp-auth.json"));
    assert_eq!(store.load("srv"), None);
    assert_eq!(store.load_checked("srv").unwrap(), None);

    let token = OAuthToken {
        access_token: "access-1".to_string(),
        refresh_token: Some("refresh-1".to_string()),
        expires_at: Some(12345),
        token_type: Some("Bearer".to_string()),
    };
    store.save("srv", &token).unwrap();
    assert_eq!(store.load("srv"), Some(token.clone()));

    let bound = OAuthToken {
        access_token: "endpoint-token".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("Bearer".to_string()),
    };
    store
        .save_for_endpoint("shared", "https://a.example/mcp", &bound)
        .unwrap();
    assert_eq!(
        store.load_for_endpoint("shared", "https://a.example/mcp"),
        Some(bound.clone())
    );
    assert_eq!(
        store.load_for_endpoint("shared", "https://b.example/mcp"),
        None
    );
    // Base save refreshes the token while preserving its endpoint binding.
    let refreshed = OAuthToken {
        access_token: "refreshed".to_string(),
        refresh_token: Some("refresh-2".to_string()),
        expires_at: Some(999),
        token_type: Some("Bearer".to_string()),
    };
    store.save("shared", &refreshed).unwrap();
    assert_eq!(
        store.load_for_endpoint("shared", "https://a.example/mcp"),
        Some(refreshed)
    );

    store.clear("srv").unwrap();
    assert_eq!(store.load("srv"), None);

    std::fs::write(store.path(), "{bad").unwrap();
    assert_eq!(store.load("other"), None);
    let checked_error = store.load_checked("other").unwrap_err();
    assert_eq!(checked_error.kind, ErrorKind::Config);
    let endpoint_error = store
        .load_for_endpoint_checked("other", "https://a.example/mcp")
        .unwrap_err();
    assert_eq!(endpoint_error.kind, ErrorKind::Config);
    let error = store.save("other", &token).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

#[cfg(unix)]
#[test]
fn file_oauth_token_store_writes_private_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let store = FileOAuthTokenStore::for_config_dir(dir.path());
    let token = OAuthToken {
        access_token: "secret".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: None,
    };
    store.save("srv", &token).unwrap();
    let mode = std::fs::metadata(store.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "mcp-auth.json must be private, got {mode:o}");
    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    store.save("other", &token).unwrap();
    let mode = std::fs::metadata(store.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "rewritten mcp-auth.json must be private, got {mode:o}"
    );
}
