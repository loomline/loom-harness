use std::collections::BTreeMap;
use std::path::Path;

use loom_core::ErrorKind;
use loom_mcp::{
    McpServerConfig, McpTool, McpToolFilter, filter_tools, load_mcp_config, load_mcp_file,
    resolve_env_refs, resolve_server_credentials, validate_server_config, validate_server_names,
};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

#[test]
fn missing_files_yield_no_servers() {
    let dir = tempdir().unwrap();
    let absent = dir
        .path()
        .join("user")
        .join("custom-mcp-servers.json")
        .join("none");
    assert_eq!(load_mcp_file(&absent).unwrap(), None);
    let user_path = dir.path().join("user").join("custom-mcp-servers.json");
    let project_path = dir.path().join("project").join("project-mcp.json");
    let settings = load_mcp_config(Some(&user_path), Some(&project_path), true).unwrap();
    assert!(settings.servers.is_empty());
    let no_user = load_mcp_config(None, Some(&project_path), true).unwrap();
    assert!(no_user.servers.is_empty());
}

#[test]
fn loads_stdio_and_http_entries_with_fields() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("custom.json");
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

    let empty = dir.path().join("empty.json");
    write_json(&empty, &json!({}));
    assert!(load_mcp_file(&empty).unwrap().unwrap().servers.is_empty());
    write_json(&empty, &json!({"mcpServers": null}));
    assert!(load_mcp_file(&empty).unwrap().unwrap().servers.is_empty());
}

#[test]
fn user_and_project_merge_with_project_precedence_only_when_trusted() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("config").join("my-mcp.json");
    let project_path = dir.path().join("workspace").join("state").join("mcp.json");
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
    // A differently named file in the same directories is not loaded.
    write_json(
        &dir.path().join("workspace").join("mcp.json"),
        &json!({"mcpServers": {"wrong-name": {"command": "must-not-load"}}}),
    );

    let untrusted = load_mcp_config(Some(&user_path), Some(&project_path), false).unwrap();
    assert_eq!(untrusted.servers.len(), 3);
    assert_eq!(
        untrusted.servers["shared"].command.as_deref(),
        Some("user-shared")
    );
    assert!(!untrusted.servers.contains_key("project-only"));
    assert!(!untrusted.servers.contains_key("wrong-name"));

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
    assert!(!trusted.servers.contains_key("wrong-name"));
}

#[test]
fn untrusted_project_file_is_not_parsed() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.json");
    let project_path = dir.path().join("project.json");
    write_json(
        &user_path,
        &json!({"mcpServers": {"user": {"command": "user-cmd"}}}),
    );
    std::fs::write(&project_path, "{not json").unwrap();

    let untrusted = load_mcp_config(Some(&user_path), Some(&project_path), false).unwrap();
    assert_eq!(untrusted.servers.len(), 1);
    assert!(untrusted.servers.contains_key("user"));

    let error = load_mcp_config(Some(&user_path), Some(&project_path), true).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(error.message.contains("failed to parse MCP config"));
}

#[test]
fn malformed_files_and_entries_fail_with_path_and_name() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp.json");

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
fn invalid_urls_and_ambiguous_servers_fail_closed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp.json");

    write_json(&path, &json!({"mcpServers": {"neither": {"args": ["a"]}}}));
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("either `command` or `url`"));

    write_json(
        &path,
        &json!({"mcpServers": {"both": {"command": "x", "url": "https://x.invalid"}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("only one of `command` or `url`"));

    write_json(
        &path,
        &json!({"mcpServers": {"plain": {"url": "http://remote.invalid/mcp"}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("must use https"));

    write_json(
        &path,
        &json!({"mcpServers": {"loopback": {"url": "http://127.0.0.1:8080/mcp"}}}),
    );
    assert!(load_mcp_file(&path).unwrap().is_some());

    write_json(
        &path,
        &json!({"mcpServers": {"no-scheme": {"url": "example.invalid/mcp"}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("invalid url"));
}

#[test]
fn url_validation_rejects_backslash_and_control_char_confusion_and_accepts_loopback() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp.json");

    for bad in [
        "http://attacker.com\\@localhost/mcp",
        "http://attacker.com\\@127.0.0.1/mcp",
        "http://attacker.com\\@[::1]/mcp",
        "http://localhost/mcp\n",
        "http://localhost\t/mcp",
        "https://",
        "http://127.0.0.2:8080/mcp",
        "http://0.0.0.0:8080/mcp",
        "file:///etc/passwd",
    ] {
        let err = validate_server_config(&path, "srv", &McpServerConfig::url(bad)).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config, "expected reject for {bad:?}");
    }

    for ok in [
        "https://example.invalid/mcp",
        "http://localhost:8080/mcp",
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
    ] {
        validate_server_config(&path, "srv", &McpServerConfig::url(ok))
            .unwrap_or_else(|err| panic!("expected accept for {ok:?}: {err}"));
    }
}

#[test]
fn server_namespace_collisions_fail_within_and_across_layers() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp.json");

    write_json(
        &path,
        &json!({
            "mcpServers": {
                "a-b": {"command": "one"},
                "a_b": {"command": "two"}
            }
        }),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("collide"));

    let user_path = dir.path().join("user.json");
    let project_path = dir.path().join("project.json");
    write_json(
        &user_path,
        &json!({"mcpServers": {"a-b": {"command": "one"}}}),
    );
    write_json(
        &project_path,
        &json!({"mcpServers": {"a_b": {"command": "two"}}}),
    );
    assert!(load_mcp_config(Some(&user_path), Some(&project_path), false).is_ok());
    let error = load_mcp_config(Some(&user_path), Some(&project_path), true).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("collide"));

    // Same name in project replaces user, so it is not a collision.
    write_json(
        &project_path,
        &json!({"mcpServers": {"a-b": {"command": "two"}}}),
    );
    let merged = load_mcp_config(Some(&user_path), Some(&project_path), true).unwrap();
    assert_eq!(merged.servers["a-b"].command.as_deref(), Some("two"));
}

#[test]
fn validation_helpers_accept_constructors_and_reject_bad_entries() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp.json");
    let config = McpServerConfig {
        command: Some("cmd".into()),
        args: vec!["--flag".into()],
        env: BTreeMap::from([("K".into(), "V".into())]),
        url: None,
        headers: BTreeMap::new(),
        disabled: false,
        trust_annotations: false,
        ..McpServerConfig::default()
    };
    validate_server_config(&path, "ok", &config).unwrap();
    validate_server_config(&path, "also-ok", &McpServerConfig::url("https://x.invalid")).unwrap();
    let error =
        validate_server_config(&path, "bad", &McpServerConfig::url("http://remote.invalid"))
            .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);

    let settings = loom_mcp::McpSettings {
        servers: BTreeMap::from([
            (
                "a-b".to_string(),
                McpServerConfig::command("one", Vec::<String>::new()),
            ),
            (
                "a_b".to_string(),
                McpServerConfig::command("two", Vec::<String>::new()),
            ),
        ]),
    };
    let error = validate_server_names(&settings).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("collide"));
}

#[test]
fn server_names_with_double_underscore_are_rejected() {
    for bad in ["a__b", "a--b", "a..b"] {
        let settings = loom_mcp::McpSettings {
            servers: BTreeMap::from([(
                bad.to_string(),
                McpServerConfig::command("one", Vec::<String>::new()),
            )]),
        };
        let error = validate_server_names(&settings).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "{bad}: {error}");
        assert!(error.message.contains("__"), "{bad}: {error}");
    }
}

#[test]
fn trust_annotations_defaults_false_and_parses_true() {
    let default: McpServerConfig = serde_json::from_value(json!({"command": "cmd"})).unwrap();
    assert!(!default.trust_annotations);
    let trusted: McpServerConfig =
        serde_json::from_value(json!({"command": "cmd", "trust_annotations": true})).unwrap();
    assert!(trusted.trust_annotations);
}

#[test]
fn validates_cwd_on_http_and_zero_timeouts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp.json");

    let mut http_with_cwd = McpServerConfig::url("https://example.invalid/mcp");
    http_with_cwd.cwd = Some(dir.path().to_path_buf());
    let err = validate_server_config(&path, "http_cwd", &http_with_cwd).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("cwd"), "{err}");

    let mut stdio_with_cwd = McpServerConfig::command("python3", ["s.py"]);
    stdio_with_cwd.cwd = Some(dir.path().to_path_buf());
    validate_server_config(&path, "stdio_cwd", &stdio_with_cwd).unwrap();

    let mut zero_connect = McpServerConfig::command("python3", ["s.py"]);
    zero_connect.connect_timeout_ms = Some(0);
    let err = validate_server_config(&path, "zc", &zero_connect).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("connect_timeout_ms"), "{err}");

    let mut zero_request = McpServerConfig::command("python3", ["s.py"]);
    zero_request.request_timeout_ms = Some(0);
    let err = validate_server_config(&path, "zr", &zero_request).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Config);
    assert!(err.message.contains("request_timeout_ms"), "{err}");
}

#[test]
fn tool_filter_supports_globs_and_deny_precedence() {
    let filter = McpToolFilter {
        allow: vec!["read_*".into(), "get_?".into(), "dangerous".into()],
        deny: vec!["read_secret*".into(), "dangerous".into()],
    };
    assert!(filter.allows("read_file"));
    assert!(filter.allows("get_a"));
    assert!(!filter.allows("get_ab"));
    assert!(!filter.allows("read_secret_key"));
    assert!(!filter.allows("dangerous"));
    assert!(!filter.allows("write_file"));

    let deny_only = McpToolFilter {
        allow: vec![],
        deny: vec!["read_resource".into(), "drop_*".into()],
    };
    assert!(deny_only.allows("echo"));
    assert!(!deny_only.allows("read_resource"));
    assert!(!deny_only.allows("drop_table"));

    let tools = vec![
        McpTool {
            name: "read_file".into(),
            description: None,
            input_schema: json!({"type": "object"}),
            annotations: None,
        },
        McpTool {
            name: "read_secret_key".into(),
            description: None,
            input_schema: json!({"type": "object"}),
            annotations: None,
        },
        McpTool {
            name: "write_file".into(),
            description: None,
            input_schema: json!({"type": "object"}),
            annotations: None,
        },
    ];
    let kept: Vec<String> = filter_tools(tools, Some(&filter))
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(kept, vec!["read_file"]);
}

#[test]
fn resolve_env_refs_expands_braced_only_and_never_leaks_secrets() {
    let lookup = |name: &str| match name {
        "TOKEN" => Some("super-secret-value".to_string()),
        "PREFIX" => Some("Bearer".to_string()),
        _ => None,
    };
    assert_eq!(
        resolve_env_refs("${PREFIX} ${TOKEN}", &lookup).unwrap(),
        "Bearer super-secret-value"
    );
    // Bare $VAR, empty ${}, invalid name, and unclosed ${ remain literal.
    assert_eq!(
        resolve_env_refs("$TOKEN ${} ${1BAD} ${TOKEN", &lookup).unwrap(),
        "$TOKEN ${} ${1BAD} ${TOKEN"
    );
    // Missing variable fails closed without leaking resolved secrets.
    let err = resolve_env_refs("${TOKEN}-${MISSING_VAR}", &lookup).unwrap_err();
    assert!(err.contains("MISSING_VAR"), "{err}");
    assert!(!err.contains("super-secret-value"), "{err}");

    let mut cfg = McpServerConfig::url("https://example.invalid/mcp");
    cfg.headers
        .insert("Authorization".into(), "Bearer ${TOKEN}".into());
    cfg.env.insert("API_KEY".into(), "${TOKEN}".into());
    let resolved = resolve_server_credentials(&cfg, &lookup).unwrap();
    assert_eq!(
        resolved.headers.get("Authorization").map(String::as_str),
        Some("Bearer super-secret-value")
    );
    assert_eq!(
        resolved.env.get("API_KEY").map(String::as_str),
        Some("super-secret-value")
    );
    // Raw config stays unmutated.
    assert_eq!(
        cfg.headers.get("Authorization").map(String::as_str),
        Some("Bearer ${TOKEN}")
    );
}
