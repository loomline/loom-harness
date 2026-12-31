use std::path::Path;

use loom_coding_agent::config::{
    Config, DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS,
    DEFAULT_MODEL_JOB_TIMEOUT_MS, ExtensionRuntimeSettings,
};
use serde_json::json;
use tempfile::tempdir;

fn write_config(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn parse(content: &str) -> Result<Config, String> {
    toml::from_str::<Config>(content).map_err(|error| error.to_string())
}

#[test]
fn extension_runtime_defaults_and_reserved_scalars_parse() {
    let defaults = parse("").unwrap();
    assert!(defaults.extension_runtime.is_default());
    assert_eq!(
        defaults.extension_runtime.max_consecutive_turns(),
        DEFAULT_MAX_CONSECUTIVE_TURNS
    );
    assert_eq!(
        defaults.extension_runtime.max_pending_inputs(),
        DEFAULT_MAX_PENDING_INPUTS
    );
    assert_eq!(
        defaults.extension_runtime.model_job_timeout_ms(),
        DEFAULT_MODEL_JOB_TIMEOUT_MS
    );
    assert_eq!(
        defaults.extension_runtime.model_job_timeout(),
        std::time::Duration::from_millis(DEFAULT_MODEL_JOB_TIMEOUT_MS)
    );

    let config = parse(
        r#"
[extensions]
max_consecutive_turns = 4
max_pending_inputs = 12
model_job_timeout_ms = 5000

[extensions.notes]
enabled = true
prefix = "note:"
limit = 3
"#,
    )
    .unwrap();
    assert!(!config.extension_runtime.is_default());
    assert_eq!(config.extension_runtime.max_consecutive_turns(), 4);
    assert_eq!(config.extension_runtime.max_pending_inputs(), 12);
    assert_eq!(config.extension_runtime.model_job_timeout_ms(), 5000);
    assert_eq!(
        config.extension_runtime,
        ExtensionRuntimeSettings {
            max_consecutive_turns: Some(4),
            max_pending_inputs: Some(12),
            model_job_timeout_ms: Some(5000),
        }
    );
    assert_eq!(
        config.extensions.get("notes"),
        Some(&json!({"enabled": true, "prefix": "note:", "limit": 3}))
    );
    assert!(!config.extensions.contains_key("max_consecutive_turns"));
    assert!(!config.extensions.contains_key("max_pending_inputs"));
    assert!(!config.extensions.contains_key("model_job_timeout_ms"));
}

#[test]
fn host_wide_enabled_parses_and_invalid_extension_values_are_rejected() {
    let defaults = parse("").unwrap();
    assert!(defaults.extensions_host_enabled());
    assert_eq!(defaults.extensions_enabled, None);

    let disabled = parse("[extensions]\nenabled = false\n").unwrap();
    assert_eq!(disabled.extensions_enabled, Some(false));
    assert!(!disabled.extensions_host_enabled());
    assert!(!disabled.extensions.contains_key("enabled"));
    assert_eq!(disabled.extension_configs().get("enabled"), None);

    let forced_enabled = parse("[extensions]\nenabled = true\n").unwrap();
    assert_eq!(forced_enabled.extensions_enabled, Some(true));
    assert!(forced_enabled.extensions_host_enabled());

    let per_extension = parse(
        "[extensions]\nenabled = false\n\n[extensions.notes]\nenabled = false\nprefix = \"n:\"\n",
    )
    .unwrap();
    assert!(!per_extension.extensions_host_enabled());
    assert!(!per_extension.extension_enabled("notes", "notes"));
    assert_eq!(
        per_extension.extensions.get("notes"),
        Some(&json!({"enabled": false, "prefix": "n:"}))
    );

    let error = parse("[extensions]\nenabled = \"no\"\n").unwrap_err();
    assert!(
        error.contains("`extensions.enabled` must be a boolean"),
        "{error}"
    );

    let error = parse("[extensions.notes]\nenabled = \"yes\"\n").unwrap_err();
    assert!(
        error.contains("`extensions.notes.enabled` must be a boolean"),
        "{error}"
    );

    let error = parse("[extensions]\nmax_consecutive_turns = \"many\"\n").unwrap_err();
    assert!(
        error.contains("`extensions.max_consecutive_turns` must be an integer"),
        "{error}"
    );

    let error = parse("[extensions]\nmax_pending_inputs = -1\n").unwrap_err();
    assert!(
        error.contains("`extensions.max_pending_inputs` is out of range"),
        "{error}"
    );

    let error = parse("[extensions]\nmodel_job_timeout_ms = -5\n").unwrap_err();
    assert!(
        error.contains("`extensions.model_job_timeout_ms` is out of range"),
        "{error}"
    );
}

#[test]
fn host_wide_disable_is_sticky_and_trust_gated() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");

    write_config(
        &user_path,
        "trust_project = false\n\n[extensions]\nenabled = true\n",
    );
    write_config(
        &project_path,
        "trust_project = true\n\n[extensions]\nenabled = false\n",
    );
    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(!untrusted.trust_project);
    assert!(
        untrusted.extensions_host_enabled(),
        "untrusted project config must not disable extensions"
    );

    write_config(
        &user_path,
        "trust_project = true\n\n[extensions]\nenabled = true\n",
    );
    let disabled_by_project = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(disabled_by_project.trust_project);
    assert!(!disabled_by_project.extensions_host_enabled());

    write_config(
        &project_path,
        "trust_project = true\n\n[extensions]\nenabled = true\n",
    );
    let enabled = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(enabled.extensions_host_enabled());

    write_config(
        &user_path,
        "trust_project = true\n\n[extensions]\nenabled = false\n",
    );
    let sticky = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(
        !sticky.extensions_host_enabled(),
        "trusted project config must not re-enable user-disabled extensions"
    );
}

#[test]
fn extension_configs_strip_enabled_and_extension_enabled_checks_id_and_name() {
    let mut config = Config::default();
    assert!(config.extension_enabled("notes", "notes"));
    config
        .extensions
        .insert("notes".into(), json!({"enabled": false, "prefix": "n:"}));
    assert!(!config.extension_enabled("notes", "notes"));
    assert_eq!(
        config.extension_configs().get("notes"),
        Some(&json!({"prefix": "n:"}))
    );

    let mut config = Config::default();
    config
        .extensions
        .insert("dir/notes".into(), json!({"enabled": false}));
    assert!(!config.extension_enabled("dir/notes", "notes"));
    config
        .extensions
        .insert("notes".into(), json!({"enabled": true, "prefix": "n:"}));
    assert!(
        config.extension_enabled("dir/notes", "notes"),
        "the manifest name table takes precedence over the extension id table"
    );
    assert_eq!(
        config.extension_configs().get("notes"),
        Some(&json!({"prefix": "n:"}))
    );
}

#[test]
fn user_layer_always_applies_and_project_extensions_require_trust() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    write_config(
        &user_path,
        r#"
trust_project = false

[extensions]
max_consecutive_turns = 8
model_job_timeout_ms = 9000

[extensions.notes]
prefix = "user:"
keep = "yes"

[extensions.user_only]
flag = true
"#,
    );
    write_config(
        &project_path,
        r#"
trust_project = true

[extensions]
max_consecutive_turns = 2
max_pending_inputs = 5

[extensions.notes]
prefix = "project:"
extra = "project"

[extensions.project_only]
flag = false
"#,
    );

    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(
        !untrusted.trust_project,
        "project trust_project must not promote itself"
    );
    assert_eq!(
        untrusted.extensions.get("notes"),
        Some(&json!({"prefix": "user:", "keep": "yes"}))
    );
    assert!(untrusted.extensions.contains_key("user_only"));
    assert!(!untrusted.extensions.contains_key("project_only"));
    assert_eq!(untrusted.extension_runtime.max_consecutive_turns(), 8);
    assert_eq!(untrusted.extension_runtime.model_job_timeout_ms(), 9000);
    assert_eq!(
        untrusted.extension_runtime.max_pending_inputs(),
        DEFAULT_MAX_PENDING_INPUTS
    );

    write_config(
        &user_path,
        r#"
trust_project = true

[extensions]
max_consecutive_turns = 8
model_job_timeout_ms = 9000

[extensions.notes]
prefix = "user:"
keep = "yes"

[extensions.user_only]
flag = true
"#,
    );
    let trusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    assert!(trusted.trust_project);
    assert_eq!(
        trusted.extensions.get("notes"),
        Some(&json!({"prefix": "project:", "keep": "yes", "extra": "project"}))
    );
    assert_eq!(
        trusted.extensions.get("user_only"),
        Some(&json!({"flag": true}))
    );
    assert_eq!(
        trusted.extensions.get("project_only"),
        Some(&json!({"flag": false}))
    );
    assert_eq!(trusted.extension_runtime.max_consecutive_turns(), 2);
    assert_eq!(trusted.extension_runtime.max_pending_inputs(), 5);
    assert_eq!(trusted.extension_runtime.model_job_timeout_ms(), 9000);
    assert_eq!(
        trusted.extension_configs().get("notes"),
        Some(&json!({"prefix": "project:", "keep": "yes", "extra": "project"}))
    );
}
